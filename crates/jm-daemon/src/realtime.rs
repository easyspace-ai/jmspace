//! Realtime change events over SSE.
//!
//! `GET /api/projects/{project}/realtime?collections=a,b&since=<id>`
//! streams document/KV changes in one project as Server-Sent
//! Events. Auth mirrors the data API: an app capability token for
//! its own project (header or `?token=`, since EventSource cannot
//! set headers) or the master token; `require_auth` projects also
//! need a logged-in end user (HttpOnly cookie reaches EventSource
//! same-origin). Event delivery is permission-filtered: document
//! events only go to subscribers holding `data.collections`, KV
//! events only to `data.kv` holders — and the document/value
//! payload rides along only under that same permission, so a
//! subscriber never sees data it could not read via the API.
//!
//! Replay: events carry a monotonic id; the hub keeps the last
//! RING_CAP events in memory. Reconnect with `Last-Event-ID`
//! (EventSource does this automatically) or `?since=` to replay
//! the missed window. If the requested point has already fallen
//! out of the ring, the first frame is `event: resync` and the
//! client must refetch state instead of trusting the stream.
//!
//! Backpressure: each subscriber has a bounded queue
//! (SUB_QUEUE). A slow consumer whose queue fills is dropped
//! (connection closed) rather than blocking writers or growing
//! memory; it reconnects and replays/resyncs via Last-Event-ID.
//! Heartbeat comment frames keep proxies from idling the stream.

use crate::{AppState, Caller, authenticate, err, request_token};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures_core::Stream;
use jm_contracts::{ApiError, permission_granted, valid_project_id};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::sync::mpsc;

const RING_CAP: usize = 2048;
const SUB_QUEUE: usize = 64;
const HEARTBEAT_SECS: u64 = 15;

#[derive(Clone, Serialize)]
pub(crate) struct ChangeEvent {
    pub id: u64,
    /// document.created | document.updated | document.deleted |
    /// kv.set | kv.deleted | project.restored
    pub kind: String,
    pub project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    /// Document id, or KV key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<String>,
    /// New document/value (absent on deletes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document: Option<serde_json::Value>,
    /// Client id of the writer (`x-jm-client-id`), so a page can
    /// ignore its own echo. Absent for server-side writers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    pub ts_ms: u128,
}

struct Subscriber {
    project: String,
    /// None = all collections.
    collections: Option<HashSet<String>>,
    can_docs: bool,
    can_kv: bool,
    tx: mpsc::Sender<ChangeEvent>,
}

impl Subscriber {
    fn wants(&self, ev: &ChangeEvent) -> bool {
        if ev.project != self.project {
            return false;
        }
        if ev.kind.starts_with("document.") {
            if !self.can_docs {
                return false;
            }
            if let (Some(want), Some(col)) = (&self.collections, &ev.collection) {
                return want.contains(col);
            }
            true
        } else if ev.kind.starts_with("kv.") {
            // A collections filter means "only these collections";
            // KV events are not in any collection, so they are
            // excluded unless the filter also names `kv`.
            if !self.can_kv {
                return false;
            }
            match &self.collections {
                None => true,
                Some(want) => want.contains("kv"),
            }
        } else {
            // project.restored etc.: anyone subscribed to the
            // project should resync.
            true
        }
    }
}

struct HubInner {
    next_id: u64,
    next_sub: u64,
    ring: VecDeque<ChangeEvent>,
    subs: HashMap<u64, Subscriber>,
}

#[derive(Clone)]
pub(crate) struct RealtimeHub {
    inner: Arc<Mutex<HubInner>>,
}

impl RealtimeHub {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HubInner {
                next_id: 1,
                next_sub: 1,
                ring: VecDeque::new(),
                subs: HashMap::new(),
            })),
        }
    }

    /// Assign an id, retain for replay, fan out non-blocking.
    /// Slow subscribers (full queue) are dropped, never waited on.
    pub(crate) fn publish(&self, mut ev: ChangeEvent) {
        let mut inner = self.inner.lock().expect("realtime mutex");
        ev.id = inner.next_id;
        inner.next_id += 1;
        inner.ring.push_back(ev.clone());
        while inner.ring.len() > RING_CAP {
            inner.ring.pop_front();
        }
        let mut drop_ids = Vec::new();
        for (id, sub) in inner.subs.iter() {
            if sub.wants(&ev) && sub.tx.try_send(ev.clone()).is_err() {
                // Full queue (slow consumer) or receiver gone.
                drop_ids.push(*id);
            }
        }
        for id in drop_ids {
            inner.subs.remove(&id);
        }
    }

    fn subscribe(
        &self,
        project: &str,
        collections: Option<HashSet<String>>,
        can_docs: bool,
        can_kv: bool,
        since: Option<u64>,
    ) -> (u64, mpsc::Receiver<ChangeEvent>, Vec<ChangeEvent>, bool) {
        let (tx, rx) = mpsc::channel(SUB_QUEUE);
        let mut inner = self.inner.lock().expect("realtime mutex");
        let sub_id = inner.next_sub;
        inner.next_sub += 1;
        let probe = Subscriber {
            project: project.to_string(),
            collections: collections.clone(),
            can_docs,
            can_kv,
            tx: tx.clone(),
        };
        let mut replay = Vec::new();
        let mut gap = false;
        if let Some(since) = since {
            if let Some(oldest) = inner.ring.front() {
                // Events since+1 .. oldest-1 are gone for good.
                gap = since + 1 < oldest.id;
            }
            replay = inner
                .ring
                .iter()
                .filter(|ev| ev.id > since && probe.wants(ev))
                .cloned()
                .collect();
        }
        inner.subs.insert(
            sub_id,
            Subscriber {
                project: project.to_string(),
                collections,
                can_docs,
                can_kv,
                tx,
            },
        );
        (sub_id, rx, replay, gap)
    }

    fn unsubscribe(&self, sub_id: u64) {
        self.inner
            .lock()
            .expect("realtime mutex")
            .subs
            .remove(&sub_id);
    }

    #[cfg(test)]
    fn subscriber_count(&self) -> usize {
        self.inner.lock().expect("realtime mutex").subs.len()
    }
}

fn event(kind: &str, project: &str) -> ChangeEvent {
    ChangeEvent {
        id: 0,
        kind: kind.to_string(),
        project: project.to_string(),
        collection: None,
        doc_id: None,
        document: None,
        origin: None,
        ts_ms: crate::unix_millis(),
    }
}

pub(crate) fn publish_doc(
    state: &AppState,
    project: &str,
    collection: &str,
    id: &str,
    document: Option<&serde_json::Value>,
    created: bool,
    origin: Option<&str>,
) {
    let kind = match document {
        None => "document.deleted",
        Some(_) if created => "document.created",
        Some(_) => "document.updated",
    };
    let mut ev = event(kind, project);
    ev.collection = Some(collection.to_string());
    ev.doc_id = Some(id.to_string());
    ev.document = document.cloned();
    ev.origin = origin.map(str::to_string);
    crate::messaging::emit_event(
        state,
        project,
        kind,
        serde_json::json!({
            "collection": collection,
            "doc_id": id,
            "document": document,
        }),
    );
    state.realtime.publish(ev);
}

pub(crate) fn publish_kv(
    state: &AppState,
    project: &str,
    key: &str,
    value: Option<&serde_json::Value>,
    origin: Option<&str>,
) {
    let mut ev = event(
        if value.is_some() {
            "kv.set"
        } else {
            "kv.deleted"
        },
        project,
    );
    ev.doc_id = Some(key.to_string());
    ev.document = value.cloned();
    ev.origin = origin.map(str::to_string);
    crate::messaging::emit_event(
        state,
        project,
        &ev.kind.clone(),
        serde_json::json!({ "key": key, "value": value }),
    );
    state.realtime.publish(ev);
}

pub(crate) fn publish_project_restored(state: &AppState, project: &str) {
    state.realtime.publish(event("project.restored", project));
}

/// Writer client id for echo suppression, if the caller sent one.
pub(crate) fn client_origin(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-jm-client-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().chars().take(64).collect::<String>())
        .filter(|s| !s.is_empty())
}

fn frame(ev: &ChangeEvent) -> Bytes {
    let data = serde_json::to_string(ev).unwrap_or_else(|_| "{}".into());
    Bytes::from(format!("id: {}\nevent: change\ndata: {data}\n\n", ev.id))
}

struct SseStream {
    hub: RealtimeHub,
    sub_id: u64,
    replay: VecDeque<Bytes>,
    rx: mpsc::Receiver<ChangeEvent>,
    heartbeat: tokio::time::Interval,
}

impl Stream for SseStream {
    type Item = Result<Bytes, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(bytes) = self.replay.pop_front() {
            return Poll::Ready(Some(Ok(bytes)));
        }
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(ev)) => return Poll::Ready(Some(Ok(frame(&ev)))),
            Poll::Ready(None) => return Poll::Ready(None), // dropped (slow) or hub gone
            Poll::Pending => {}
        }
        if self.heartbeat.poll_tick(cx).is_ready() {
            return Poll::Ready(Some(Ok(Bytes::from(": heartbeat\n\n"))));
        }
        Poll::Pending
    }
}

impl Drop for SseStream {
    fn drop(&mut self) {
        self.hub.unsubscribe(self.sub_id);
    }
}

fn query_param(req: &Request, name: &str) -> Option<String> {
    req.uri().query().and_then(|q| {
        q.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == name).then(|| v.to_string())
        })
    })
}

/// GET /api/projects/{project}/realtime — SSE stream.
pub(crate) async fn subscribe(
    State(state): State<AppState>,
    Path(project): Path<String>,
    req: Request,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    if !valid_project_id(&project) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid project id"));
    }
    let (can_docs, can_kv) = if !state.auth.enabled {
        (true, true)
    } else {
        let Some(token) = request_token(&req) else {
            return Err(err(StatusCode::UNAUTHORIZED, "missing capability token"));
        };
        // API key: scopes decide event visibility; bypasses
        // require_auth (machine credential, see apikeys.rs).
        match crate::apikeys::authenticate_key(&state, &token) {
            crate::apikeys::KeyAuth::Ok(info) => {
                if info.project != project {
                    return Err(err(
                        StatusCode::FORBIDDEN,
                        "api key may only access its own project",
                    ));
                }
                let docs = info.has_scope("data.collections");
                let kv = info.has_scope("data.kv");
                if !docs && !kv {
                    return Err(err(
                        StatusCode::FORBIDDEN,
                        "realtime needs data.collections or data.kv scope",
                    ));
                }
                (docs, kv)
            }
            crate::apikeys::KeyAuth::Invalid(msg) => {
                return Err(err(StatusCode::UNAUTHORIZED, msg));
            }
            crate::apikeys::KeyAuth::NotAKey => match authenticate(&state, &token) {
                Caller::Master => (true, true),
                Caller::App(m) => {
                    if m.id != project {
                        return Err(err(
                            StatusCode::FORBIDDEN,
                            "app token may only access its own project",
                        ));
                    }
                    let docs = permission_granted(&m.permissions, "data.collections");
                    let kv = permission_granted(&m.permissions, "data.kv");
                    if !docs && !kv {
                        return Err(err(
                            StatusCode::FORBIDDEN,
                            "realtime needs data.collections or data.kv permission",
                        ));
                    }
                    crate::auth::enforce_user(&state, &project, req.headers())?;
                    (docs, kv)
                }
                Caller::Invalid => {
                    return Err(err(StatusCode::UNAUTHORIZED, "invalid token"));
                }
            },
        }
    };

    let collections = query_param(&req, "collections").map(|raw| {
        raw.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<HashSet<_>>()
    });
    let since = req
        .headers()
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| query_param(&req, "since").and_then(|s| s.parse::<u64>().ok()));

    let (sub_id, rx, replay, gap) =
        state
            .realtime
            .subscribe(&project, collections, can_docs, can_kv, since);
    let mut frames: VecDeque<Bytes> = VecDeque::new();
    // Opening comment flushes headers so clients see the stream
    // open immediately (and proxies don't buffer).
    frames.push_back(Bytes::from(": connected\n\n"));
    if gap {
        frames.push_back(Bytes::from(
            "event: resync\ndata: {\"reason\":\"replay_gap\"}\n\n",
        ));
    }
    frames.extend(replay.iter().map(frame));

    let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(HEARTBEAT_SECS));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let stream = SseStream {
        hub: state.realtime.clone(),
        sub_id,
        replay: frames,
        rx,
        heartbeat,
    };
    let mut resp = Response::new(Body::from_stream(stream));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        "text/event-stream".parse().expect("static header"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        "no-cache".parse().expect("static header"),
    );
    headers.insert("x-accel-buffering", "no".parse().expect("static header"));
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc_ev(project: &str, collection: &str) -> ChangeEvent {
        let mut ev = event("document.updated", project);
        ev.collection = Some(collection.into());
        ev.doc_id = Some("d1".into());
        ev
    }

    #[test]
    fn filter_and_permission() {
        let hub = RealtimeHub::new();
        let (_id, mut rx, replay, gap) = hub.subscribe(
            "p1",
            Some(["bases".to_string()].into_iter().collect()),
            true,
            false,
            None,
        );
        assert!(replay.is_empty() && !gap);
        hub.publish(doc_ev("p1", "other")); // filtered out
        hub.publish(doc_ev("p2", "bases")); // other project
        let mut kv = event("kv.set", "p1");
        kv.doc_id = Some("k".into());
        hub.publish(kv); // no kv permission
        hub.publish(doc_ev("p1", "bases"));
        let got = rx.try_recv().expect("one event");
        assert_eq!(got.collection.as_deref(), Some("bases"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn replay_and_gap() {
        let hub = RealtimeHub::new();
        for _ in 0..3 {
            hub.publish(doc_ev("p1", "bases"));
        }
        let (_id, _rx, replay, gap) = hub.subscribe("p1", None, true, true, Some(1));
        assert!(!gap);
        assert_eq!(replay.iter().map(|e| e.id).collect::<Vec<_>>(), vec![2, 3]);
        // Overflow the ring, then ask from before the window.
        for _ in 0..(RING_CAP + 5) {
            hub.publish(doc_ev("p1", "bases"));
        }
        let (_id, _rx, _replay, gap) = hub.subscribe("p1", None, true, true, Some(1));
        assert!(gap);
    }

    #[test]
    fn slow_consumer_dropped() {
        let hub = RealtimeHub::new();
        let (_id, _rx, _, _) = hub.subscribe("p1", None, true, true, None);
        assert_eq!(hub.subscriber_count(), 1);
        for _ in 0..(SUB_QUEUE + 1) {
            hub.publish(doc_ev("p1", "bases"));
        }
        assert_eq!(hub.subscriber_count(), 0);
    }
}
