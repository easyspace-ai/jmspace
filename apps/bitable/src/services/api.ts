// Bitable app API adapter for the jmspace base.
//
// The old ketable backend (Express + GoatBase) is gone. This app now
// talks only to jm-daemon's generic capabilities, same-origin:
//   - document collections: each BitableBase is one document in the
//     `bases` collection of project `bitable`
//   - files: attachment uploads
//   - health
// AI goes through the daemon AI gateway (ai.chat permission).
// Backups are daemon project snapshots (data.backup permission):
// one .jmbak package with the whole project DB + attachments.
// Automation outbound webhooks go through the daemon messaging
// pipeline (webhooks permission): HMAC-signed, retried, SSRF-
// checked, delivery-logged. WebDAV backup sync and orphan
// attachment cleanup are daemon capabilities too (data.backup /
// files permissions); automation email goes through the daemon
// SMTP pipeline (mail.send), scheduled rules run in a daemon
// JS function (functions/automation.js).

import type {
  BackupSummary,
  BaseSummary,
  BitableBase,
  CellValue,
  DataTable,
  FieldSchema,
  FilterRule,
  RecordComment,
  SortRule,
  TableRecord,
  TeamMember,
} from '../types';
import { createEmptyBase, SEED_BASE } from '../data/seedData';

export type BackendMode = 'jmspace';

const PROJECT = 'bitable';

// Capability token injected by jm-daemon into the served index page
// (window.__JM_APP__), bound to this app + its manifest permissions.
const APP_TOKEN: string | undefined = (window as any).__JM_APP__?.token;
const authHeaders: Record<string, string> = APP_TOKEN
  ? { Authorization: `Bearer ${APP_TOKEN}` }
  : {};

// Per-page client id: tags this window's writes so the realtime
// stream can suppress our own echo (other windows still update).
const CLIENT_ID =
  'bitable-' +
  (globalThis.crypto?.randomUUID?.() ??
    Math.random().toString(36).slice(2) + Date.now().toString(36));

/** File URLs load via <img>/<a>, which cannot send headers; the
 *  daemon also accepts ?token= for file fetches. Stored URLs stay
 *  clean; the token is appended at render time. */
export function fileUrlWithToken(url: string): string {
  if (!APP_TOKEN || !url?.startsWith('/api/') || url.includes('token=')) return url;
  return `${url}?token=${encodeURIComponent(APP_TOKEN)}`;
}
const COLLECTION = 'bases';
const root = `/api/projects/${PROJECT}/collections/${COLLECTION}`;

export interface BackendHealth {
  ok: boolean;
  mode: BackendMode;
  daemonVersion: string | null;
}

// --- End-user login gate -------------------------------------------------
// When the daemon project has require_auth on (server deployment),
// data calls return 401 {code: "auth_required"} until the user
// logs in. The session itself is an HttpOnly cookie set by the
// daemon; this overlay only collects credentials and retries the
// original request once. Concurrent 401s share one prompt.
let loginGatePromise: Promise<void> | null = null;

function ensureLoggedIn(): Promise<void> {
  if (loginGatePromise) return loginGatePromise;
  loginGatePromise = new Promise<void>((resolve) => {
    const overlay = document.createElement('div');
    overlay.id = 'jm-login-overlay';
    overlay.style.cssText =
      'position:fixed;inset:0;background:rgba(32,33,36,.82);backdrop-filter:blur(6px);z-index:99999;' +
      'display:flex;align-items:center;justify-content:center;font-family:' +
      '-apple-system,"PingFang SC","Microsoft YaHei",sans-serif';
    overlay.innerHTML =
      '<div style="background:#fff;border-radius:16px;padding:28px;width:min(380px,90vw);' +
      'box-shadow:0 8px 32px rgba(0,0,0,.25)">' +
      '<h2 style="font-size:18px;margin:0 0 6px">多维表格</h2>' +
      '<p id="jm-login-hint" style="font-size:13px;color:#5f6368;line-height:1.6;margin:0 0 16px">' +
      '该部署已开启用户认证，请登录后继续。没有账号可直接注册（首个注册用户为管理员）。</p>' +
      '<div id="jm-login-error" style="display:none;background:#fce8e6;color:#a50e0e;' +
      'border-radius:10px;padding:10px 12px;font-size:13px;margin-bottom:12px"></div>' +
      '<input id="jm-login-email" type="email" placeholder="邮箱" autocomplete="username" ' +
      'style="width:100%;box-sizing:border-box;padding:10px 12px;border:1px solid #dadce0;' +
      'border-radius:10px;font-size:14px;margin-bottom:10px">' +
      '<input id="jm-login-password" type="password" placeholder="密码（至少 8 位）" ' +
      'autocomplete="current-password" style="width:100%;box-sizing:border-box;padding:10px 12px;' +
      'border:1px solid #dadce0;border-radius:10px;font-size:14px;margin-bottom:14px">' +
      '<input id="jm-login-invite" placeholder="邀请码" style="display:none;width:100%;' +
      'box-sizing:border-box;padding:10px 12px;border:1px solid #dadce0;border-radius:10px;' +
      'font-size:14px;margin-bottom:14px">' +
      '<div id="jm-login-note" style="display:none;background:#e8f0fe;color:#174ea6;' +
      'border-radius:10px;padding:10px 12px;font-size:13px;margin-bottom:12px"></div>' +
      '<div id="jm-login-oauth"></div>' +
      '<button id="jm-login-submit" style="width:100%;padding:11px;border:0;border-radius:10px;' +
      'background:#1a73e8;color:#fff;font-size:14px;cursor:pointer">登录</button>' +
      '<button id="jm-login-toggle" style="width:100%;padding:9px;border:0;background:none;' +
      'color:#1a73e8;font-size:13px;cursor:pointer;margin-top:6px">没有账号？注册</button>' +
      '<button id="jm-login-forgot" style="width:100%;padding:9px;border:0;background:none;' +
      'color:#5f6368;font-size:13px;cursor:pointer">忘记密码？</button>' +
      '<button id="jm-login-resend" style="display:none;width:100%;padding:9px;border:0;' +
      'background:none;color:#1a73e8;font-size:13px;cursor:pointer">重新发送验证邮件</button></div>';
    document.body.appendChild(overlay);
    let mode: 'login' | 'register' | 'forgot' = 'login';
    let registration: string = 'open';
    let mailConfigured = false;
    const emailEl = overlay.querySelector<HTMLInputElement>('#jm-login-email')!;
    const passwordEl = overlay.querySelector<HTMLInputElement>('#jm-login-password')!;
    const inviteEl = overlay.querySelector<HTMLInputElement>('#jm-login-invite')!;
    const errorEl = overlay.querySelector<HTMLDivElement>('#jm-login-error')!;
    const noteEl = overlay.querySelector<HTMLDivElement>('#jm-login-note')!;
    const hintEl = overlay.querySelector<HTMLParagraphElement>('#jm-login-hint')!;
    const submitEl = overlay.querySelector<HTMLButtonElement>('#jm-login-submit')!;
    const toggleEl = overlay.querySelector<HTMLButtonElement>('#jm-login-toggle')!;
    const forgotEl = overlay.querySelector<HTMLButtonElement>('#jm-login-forgot')!;
    const resendEl = overlay.querySelector<HTMLButtonElement>('#jm-login-resend')!;
    emailEl.focus();
    const showNote = (text: string) => {
      noteEl.textContent = text;
      noteEl.style.display = 'block';
    };
    const applyMode = () => {
      submitEl.textContent =
        mode === 'login' ? '登录' : mode === 'register' ? '注册并登录' : '发送重置邮件';
      toggleEl.textContent = mode === 'register' ? '已有账号？登录' : '没有账号？注册';
      toggleEl.style.display = registration === 'closed' && mode !== 'register' ? 'none' : 'block';
      passwordEl.style.display = mode === 'forgot' ? 'none' : 'block';
      inviteEl.style.display = mode === 'register' && registration === 'invite' ? 'block' : 'none';
      forgotEl.style.display = mode === 'forgot' ? 'none' : 'block';
      errorEl.style.display = 'none';
    };
    // Registration / verification policy drives the gate shape.
    void fetch(`/api/projects/${PROJECT}/auth/config`, { headers: authHeaders })
      .then((r) => r.json())
      .then((cfg) => {
        registration = cfg.registration || 'open';
        mailConfigured = !!cfg.mail_configured;
        if (registration === 'closed') {
          hintEl.textContent = '该部署已开启用户认证且关闭注册，请用已有账号登录，或联系管理员创建账号。';
        } else if (registration === 'invite') {
          hintEl.textContent = '该部署已开启用户认证，注册需要邀请码。已有账号直接登录。';
        }
        if (!mailConfigured) forgotEl.textContent = '忘记密码？（邮件未配置，联系管理员重置）';
        // OAuth buttons only when the daemon has a configured,
        // enabled provider for this project.
        const oauthEl = overlay.querySelector<HTMLDivElement>('#jm-login-oauth')!;
        const providers: Array<{ id: string; label: string; start_url: string }> =
          Array.isArray(cfg.oauth_providers) ? cfg.oauth_providers : [];
        oauthEl.innerHTML = providers
          .map(
            (p) =>
              '<button data-oauth="' + p.id + '" style="width:100%;padding:11px;' +
              'border:1px solid #dadce0;border-radius:10px;background:#fff;color:#202124;' +
              'font-size:14px;cursor:pointer;margin-bottom:10px">使用 ' +
              String(p.label).replace(/[<>&"]/g, '') + ' 登录</button>',
          )
          .join('');
        oauthEl.querySelectorAll<HTMLButtonElement>('button[data-oauth]').forEach((btn) => {
          btn.onclick = () => {
            const p = providers.find((x) => x.id === btn.dataset.oauth);
            if (p) {
              window.location.href =
                p.start_url + '?return_to=' + encodeURIComponent(window.location.pathname);
            }
          };
        });
        applyMode();
      })
      .catch(() => undefined);
    toggleEl.onclick = () => {
      mode = mode === 'register' ? 'login' : 'register';
      applyMode();
    };
    forgotEl.onclick = () => {
      mode = 'forgot';
      applyMode();
    };
    resendEl.onclick = async () => {
      resendEl.disabled = true;
      try {
        const res = await fetch(`/api/projects/${PROJECT}/auth/resend-verification`, {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'Content-Type': 'application/json', ...authHeaders },
          body: JSON.stringify({ email: emailEl.value }),
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) throw new Error(data.error || `请求失败 (${res.status})`);
        showNote(data.note || '验证邮件已发送，请查收。');
      } catch (e) {
        errorEl.textContent = e instanceof Error ? e.message : String(e);
        errorEl.style.display = 'block';
      } finally {
        resendEl.disabled = false;
      }
    };
    const submit = async () => {
      submitEl.disabled = true;
      errorEl.style.display = 'none';
      try {
        if (mode === 'forgot') {
          const res = await fetch(`/api/projects/${PROJECT}/auth/password-reset/request`, {
            method: 'POST',
            credentials: 'same-origin',
            headers: { 'Content-Type': 'application/json', ...authHeaders },
            body: JSON.stringify({ email: emailEl.value }),
          });
          const data = await res.json().catch(() => ({}));
          if (!res.ok) throw new Error(data.error || `请求失败 (${res.status})`);
          showNote(data.note || '如果该邮箱已注册，重置邮件已发送，请查收。');
          submitEl.disabled = false;
          return;
        }
        const res = await fetch(`/api/projects/${PROJECT}/auth/${mode}`, {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'Content-Type': 'application/json', ...authHeaders },
          body: JSON.stringify({
            email: emailEl.value,
            password: passwordEl.value,
            ...(mode === 'register' && inviteEl.value
              ? { invite_code: inviteEl.value }
              : {}),
          }),
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) {
          if (data.code === 'email_unverified') resendEl.style.display = 'block';
          throw new Error(data.error || `请求失败 (${res.status})`);
        }
        if (data.email_verification_required) {
          mode = 'login';
          applyMode();
          resendEl.style.display = 'block';
          showNote(data.note || '注册成功，请点击验证邮件中的链接完成验证后再登录。');
          submitEl.disabled = false;
          return;
        }
        overlay.remove();
        loginGatePromise = null;
        resolve();
      } catch (e) {
        errorEl.textContent = e instanceof Error ? e.message : String(e);
        errorEl.style.display = 'block';
        submitEl.disabled = false;
      }
    };
    submitEl.onclick = submit;
    passwordEl.onkeydown = (e) => {
      if (e.key === 'Enter') void submit();
    };
  });
  return loginGatePromise;
}

async function request(path: string, options: RequestInit = {}, retried = false): Promise<any> {
  const res = await fetch(path, {
    credentials: 'same-origin',
    ...options,
    headers: {
      'Content-Type': 'application/json',
      'x-jm-client-id': CLIENT_ID,
      ...authHeaders,
    },
  });
  if (res.status === 404) return null;
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
    if (res.status === 401 && data.code === 'auth_required' && !retried) {
      await ensureLoggedIn();
      return request(path, options, true);
    }
    throw new Error(data.error || `请求失败 (${res.status})`);
  }
  return res.status === 204 ? null : res.json();
}

export async function fetchHealth(): Promise<BackendHealth | null> {
  try {
    const res = await fetch('/health');
    if (!res.ok) return null;
    const data = await res.json();
    return { ok: data.status === 'ok', mode: 'jmspace', daemonVersion: data.version ?? null };
  } catch {
    return null;
  }
}

function summarize(base: BitableBase): BaseSummary {
  return {
    id: base.id,
    title: base.title,
    isStarred: base.isStarred,
    tableCount: base.tables.length,
    recordCount: base.tables.reduce((acc, t) => acc + t.records.length, 0),
    updatedAt: base.updatedAt,
  };
}

async function listBaseDocs(): Promise<BitableBase[]> {
  const data = await request(root);
  return (data?.documents ?? []) as BitableBase[];
}

export async function listBasesApi(): Promise<{ mode: BackendMode; bases: BaseSummary[] }> {
  const docs = await listBaseDocs();
  return { mode: 'jmspace', bases: docs.map(summarize) };
}

export async function fetchBaseByIdApi(
  baseId: string
): Promise<{ mode: BackendMode; base: BitableBase }> {
  const data = await request(`${root}/${encodeURIComponent(baseId)}`);
  if (!data?.document) throw new Error('未找到该多维表格');
  return { mode: 'jmspace', base: data.document as BitableBase };
}

/** Legacy single-base shortcut: first stored base, seeding on first run. */
export async function fetchBase(): Promise<{ mode: BackendMode; base: BitableBase }> {
  const docs = await listBaseDocs();
  if (docs.length > 0) return { mode: 'jmspace', base: docs[0] };
  const seed = structuredClone(SEED_BASE);
  await saveBaseByIdApi(seed);
  return { mode: 'jmspace', base: seed };
}

export async function createBaseApi(title: string): Promise<BitableBase> {
  const base = createEmptyBase(title);
  await saveBaseByIdApi(base);
  return base;
}

export async function saveBaseByIdApi(base: BitableBase): Promise<BackendMode> {
  const normalized = { ...base, updatedAt: new Date().toISOString() };
  await request(`${root}/${encodeURIComponent(base.id)}`, {
    method: 'PUT',
    body: JSON.stringify(normalized),
  });
  return 'jmspace';
}

export async function saveFullBase(base: BitableBase): Promise<BackendMode> {
  return saveBaseByIdApi(base);
}

export async function deleteBaseApi(baseId: string): Promise<void> {
  const docs = await listBaseDocs();
  if (docs.length <= 1) throw new Error('至少保留一个多维表格');
  await request(`${root}/${encodeURIComponent(baseId)}`, { method: 'DELETE' });
}

export interface BaseChangeEvent {
  kind: string;
  doc_id?: string;
  document?: BitableBase;
  origin?: string;
}

/**
 * Realtime: subscribe to `bases` document changes from other
 * windows/users (own writes are echo-suppressed via CLIENT_ID).
 * EventSource reconnects automatically and the daemon replays
 * missed events by Last-Event-ID; `onResync` means the replay
 * window was missed (or the project was restored) and the caller
 * must refetch. Returns an unsubscribe function.
 */
export function subscribeBasesRealtime(
  onChange: (ev: BaseChangeEvent) => void,
  onResync: () => void
): () => void {
  let closed = false;
  let source: EventSource | null = null;
  let retryTimer: number | null = null;
  let backoff = 1000;
  const connect = () => {
    if (closed) return;
    const qs = new URLSearchParams({ collections: COLLECTION });
    if (APP_TOKEN) qs.set('token', APP_TOKEN);
    source = new EventSource(`/api/projects/${PROJECT}/realtime?${qs}`);
    source.addEventListener('change', (msg) => {
      backoff = 1000;
      try {
        const ev = JSON.parse((msg as MessageEvent).data) as BaseChangeEvent;
        if (ev.origin === CLIENT_ID) return; // own echo
        if (ev.kind === 'project.restored') {
          onResync();
          return;
        }
        onChange(ev);
      } catch {
        // ignore malformed frames
      }
    });
    source.addEventListener('resync', () => onResync());
    source.onerror = () => {
      // EventSource hides the status: a 401 (require_auth session
      // expired) looks like a network drop. Probe through the
      // normal request path, which raises the login gate when
      // needed, then reconnect with backoff.
      source?.close();
      source = null;
      if (closed) return;
      retryTimer = window.setTimeout(async () => {
        await request(root).catch(() => null);
        connect();
      }, backoff);
      backoff = Math.min(backoff * 2, 15000);
    };
  };
  connect();
  return () => {
    closed = true;
    if (retryTimer) window.clearTimeout(retryTimer);
    source?.close();
  };
}

/** Fast path for cell edits: patch one record inside its base document. */
export async function upsertRecordApi(
  tableId: string,
  record: TableRecord,
  baseId?: string
): Promise<void> {
  const { base } = baseId ? await fetchBaseByIdApi(baseId) : await fetchBase();
  const table = base.tables.find((t) => t.id === tableId);
  if (!table) throw new Error('未找到数据表');
  const idx = table.records.findIndex((r) => r.id === record.id);
  if (idx >= 0) table.records[idx] = record;
  else table.records.push(record);
  await saveBaseByIdApi(base);
}

export async function addCommentApi(recordId: string, comment: RecordComment): Promise<void> {
  const docs = await listBaseDocs();
  for (const base of docs) {
    for (const table of base.tables) {
      const record = table.records.find((r) => r.id === recordId);
      if (record) {
        record.comments = [...(record.comments ?? []), comment];
        await saveBaseByIdApi(base);
        return;
      }
    }
  }
  throw new Error('未找到记录');
}

export async function importBaseApi(
  base: BitableBase
): Promise<{ mode: BackendMode; base: BitableBase }> {
  await saveBaseByIdApi(base);
  return { mode: 'jmspace', base };
}

export async function resetBaseApi(): Promise<{ mode: BackendMode; base: BitableBase }> {
  const seed = structuredClone(SEED_BASE);
  await saveBaseByIdApi(seed);
  return { mode: 'jmspace', base: seed };
}

export async function uploadFileApi(file: File): Promise<{
  id: string;
  name: string;
  url: string;
  type: 'image' | 'file';
}> {
  const dataUrl = await new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result || ''));
    reader.onerror = () => reject(new Error('读取文件失败'));
    reader.readAsDataURL(file);
  });
  const data = await request(`/api/projects/${PROJECT}/files`, {
    method: 'POST',
    body: JSON.stringify({ name: file.name, data: dataUrl }),
  });
  return {
    id: data.id,
    name: data.name,
    url: data.url,
    type: file.type.startsWith('image/') ? 'image' : 'file',
  };
}

// ---------------------------------------------------------------------------
// AI via the daemon gateway (POST /api/ai/chat). The model and API
// key live in the daemon config; this app only holds its capability
// token and must declare the `ai.chat` manifest permission. Prompt
// assembly + result coercion happen here in the adapter layer.
// ---------------------------------------------------------------------------

export interface AIStatus {
  configured: boolean;
  baseUrlOrigin: string | null;
  model: string | null;
  hasApiKey: boolean;
  providerHint: string;
}

const AI_NOT_CONFIGURED_HINT =
  'AI 网关尚未配置模型：请在 daemon 数据目录的 ai.json 填写 base_url/model/api_key（支持 OpenAI 兼容接口与本地 Ollama），或设置 JM_AI_BASE_URL/JM_AI_MODEL/JM_AI_API_KEY 环境变量';

export async function fetchAIStatus(): Promise<AIStatus | null> {
  try {
    const res = await fetch('/api/ai/status', { headers: authHeaders });
    if (!res.ok) {
      return {
        configured: false,
        baseUrlOrigin: null,
        model: null,
        hasApiKey: false,
        providerHint:
          res.status === 403
            ? '本 APP 未声明 ai.chat 权限，无法使用 AI 网关'
            : AI_NOT_CONFIGURED_HINT,
      };
    }
    const data = await res.json();
    return {
      configured: Boolean(data.configured),
      baseUrlOrigin: data.base_url_origin ?? null,
      model: data.model ?? null,
      hasApiKey: Boolean(data.has_api_key),
      providerHint: data.configured
        ? (data.provider_hint ?? 'OpenAI 兼容接口')
        : AI_NOT_CONFIGURED_HINT,
    };
  } catch {
    return null;
  }
}

async function aiChat(
  system: string,
  user: string,
  options?: { temperature?: number; maxTokens?: number; signal?: AbortSignal; _authRetried?: boolean }
): Promise<string> {
  const res = await fetch('/api/ai/chat', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', ...authHeaders },
    signal: options?.signal,
    body: JSON.stringify({
      messages: [
        { role: 'system', content: system.slice(0, 8000) },
        { role: 'user', content: user.slice(0, 24000) },
      ],
      temperature: options?.temperature ?? 0.3,
      max_tokens: options?.maxTokens ?? 1024,
    }),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    if (res.status === 401 && data.code === 'auth_required' && !options?._authRetried) {
      await ensureLoggedIn();
      return aiChat(system, user, { ...options, _authRetried: true });
    }
    throw new Error(data.error || `AI 网关请求失败 (${res.status})`);
  }
  const content = String(data.content ?? '').trim();
  if (!content) throw new Error('AI 接口未返回有效文本内容');
  return content;
}

/** Streaming variant: onDelta fires per model chunk (SSE). */
async function aiChatStream(
  system: string,
  user: string,
  options: {
    temperature?: number;
    maxTokens?: number;
    onDelta?: (text: string) => void;
    _authRetried?: boolean;
  }
): Promise<string> {
  const res = await fetch('/api/ai/chat/stream', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: 'text/event-stream', ...authHeaders },
    body: JSON.stringify({
      messages: [
        { role: 'system', content: system.slice(0, 8000) },
        { role: 'user', content: user.slice(0, 24000) },
      ],
      temperature: options.temperature ?? 0.3,
      max_tokens: options.maxTokens ?? 1024,
    }),
  });
  if (!res.ok || !res.body) {
    const data = await res.json().catch(() => ({}));
    if (res.status === 401 && data.code === 'auth_required' && !options._authRetried) {
      await ensureLoggedIn();
      return aiChatStream(system, user, { ...options, _authRetried: true });
    }
    throw new Error(data.error || `AI 网关请求失败 (${res.status})`);
  }
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  let content = '';
  let finished = false;
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    let idx;
    while ((idx = buffer.indexOf('\n\n')) >= 0) {
      const frame = buffer.slice(0, idx);
      buffer = buffer.slice(idx + 2);
      let event = 'message';
      let data = '';
      for (const line of frame.split('\n')) {
        if (line.startsWith('event:')) event = line.slice(6).trim();
        else if (line.startsWith('data:')) data += line.slice(5).trim();
      }
      if (!data) continue;
      const parsed = JSON.parse(data);
      if (event === 'delta') {
        content += parsed.delta || '';
        options.onDelta?.(content);
      } else if (event === 'done') {
        content = String(parsed.content ?? content);
        finished = true;
      } else if (event === 'error') {
        throw new Error(parsed.error || 'AI 流式响应错误');
      }
    }
  }
  if (!finished) throw new Error('AI 流式响应未正常结束');
  const text = content.trim();
  if (!text) throw new Error('AI 接口未返回有效文本内容');
  return text;
}

function extractJsonObject(raw: string): Record<string, unknown> | null {
  const trimmed = raw.trim();
  const fenced = trimmed.match(/```(?:json)?\s*([\s\S]*?)```/i);
  const candidate = fenced ? fenced[1].trim() : trimmed;
  for (const text of [candidate, candidate.slice(candidate.indexOf('{'), candidate.lastIndexOf('}') + 1)]) {
    try {
      const parsed = JSON.parse(text);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        return parsed as Record<string, unknown>;
      }
    } catch {
      // try next candidate
    }
  }
  return null;
}

function makeId(prefix: string): string {
  return `${prefix}_${Math.random().toString(36).slice(2, 9)}`;
}

const OPTION_COLORS = [
  'blue',
  'emerald',
  'amber',
  'rose',
  'indigo',
  'violet',
  'cyan',
  'slate',
] as const;

const VALID_FIELD_TYPES = new Set([
  'text',
  'longText',
  'select',
  'multiSelect',
  'owner',
  'date',
  'dateRange',
  'number',
  'rating',
  'progress',
  'checkbox',
  'url',
]);

export async function generateAICellApi(params: {
  mode: string;
  prompt: string;
  contextText: string;
  signal?: AbortSignal;
}): Promise<string> {
  const raw = await aiChat(
    '你是一个多维表格内置的数据整理助手。严格遵循用户指令，只输出最终单元格文本结果，不要输出 Markdown 代码块、解释说明或多余前缀。',
    [`任务类型: ${params.mode}`, `指令要求: ${params.prompt}`, '', '当前记录参考字段:', params.contextText || '(空)'].join('\n'),
    { temperature: 0.2, maxTokens: 320, signal: params.signal }
  );
  return raw.replace(/^["'`]+|["'`]+$/g, '').trim();
}

export async function testAIConnectionApi(): Promise<{
  ok: boolean;
  latencyMs: number;
  model: string | null;
  reply: string;
}> {
  const status = await fetchAIStatus();
  const started = Date.now();
  const reply = await aiChat('你是连通性测试助手，请只回复 OK。', 'ping', {
    temperature: 0,
    maxTokens: 16,
  });
  return {
    ok: true,
    latencyMs: Date.now() - started,
    model: status?.model ?? null,
    reply: reply.slice(0, 40),
  };
}

export async function generateAIFormulaApi(
  instruction: string,
  fieldNames: string[]
): Promise<string> {
  const list = fieldNames.map((n) => `{${n}}`).join('、');
  const raw = await aiChat(
    `你是飞书多维表格公式专家。只输出一条可直接求值的纯公式表达式（不要等号、不要代码块、不要任何解释）。
允许的语法：
- 字段引用：{字段名}（当前表可用字段：${list || '无'}）
- 运算符：+ - * / % & = != > < >= <=
- 函数：IF(cond, a, b), AND(...), OR(...), NOT(x), SUM(...), AVG(...), MIN(...), MAX(...), ROUND(x, digits), ABS(x), CONCAT(...), LEN(s), UPPER(s), LOWER(s), TRIM(s), TODAY(), DATEDIFF(d1, d2), ISBLANK(x)`,
    instruction,
    { temperature: 0.1, maxTokens: 160 }
  );
  return raw
    .replace(/^```[\w]*\s*|\s*```$/g, '')
    .replace(/^=+/, '')
    .replace(/^["'`]+|["'`]+$/g, '')
    .trim();
}

export async function createTableWithAIApi(
  prompt: string,
  members: TeamMember[]
): Promise<DataTable> {
  const raw = await aiChat(
    `你是飞书多维表格建模专家。根据用户的自然语言需求，设计一张结构清晰的数据表并生成 4 条真实感强的示例记录。
必须只输出纯 JSON 对象（不要任何解释），格式严格如下：
{
  "name": "数据表中文名（4-8字）",
  "description": "一句话说明用途",
  "fields": [
    {
      "name": "字段中文名",
      "type": "text | longText | select | multiSelect | date | number | rating | progress | checkbox | url",
      "isPrimary": true,
      "options": ["选项1", "选项2"]
    }
  ],
  "records": [
    { "字段中文名": "示例值" }
  ]
}
规则：
1. fields 数量控制在 6-9 个，第 1 个字段必须是 text 且 isPrimary 为 true。
2. 只有在 type 为 select 或 multiSelect 时提供 options 字符串数组（3-5项）。
3. records 里 number/rating/progress 填数字，checkbox 填布尔值，date 填 YYYY-MM-DD，select 填某个 option 文案，multiSelect 填 option 文案数组。`,
    prompt,
    { temperature: 0.4, maxTokens: 2048 }
  );
  const parsed = extractJsonObject(raw);
  if (!parsed) {
    throw new Error('模型返回内容无法解析为合法 JSON 表结构，请重试或换个描述。');
  }
  const rawFields = Array.isArray(parsed.fields) ? parsed.fields : [];
  if (rawFields.length === 0) {
    throw new Error('模型未生成有效字段列表，请补充更具体的描述后重试。');
  }
  const fields: FieldSchema[] = rawFields.slice(0, 12).map((item, idx) => {
    const obj = (item ?? {}) as Record<string, unknown>;
    const rawType = typeof obj.type === 'string' ? obj.type.trim() : 'text';
    const type = (idx === 0 ? 'text' : VALID_FIELD_TYPES.has(rawType) ? rawType : 'text') as FieldSchema['type'];
    const name =
      typeof obj.name === 'string' && obj.name.trim()
        ? obj.name.trim().slice(0, 18)
        : `字段${idx + 1}`;
    const schema: FieldSchema = {
      id: makeId('f'),
      name,
      type,
      width: idx === 0 ? 240 : type === 'longText' ? 200 : type === 'multiSelect' ? 168 : type === 'progress' ? 144 : 128,
      ...(idx === 0 ? { isPrimary: true } : {}),
    };
    if ((type === 'select' || type === 'multiSelect') && Array.isArray(obj.options)) {
      schema.options = obj.options
        .filter((x): x is string => typeof x === 'string' && x.trim().length > 0)
        .slice(0, 8)
        .map((label, oi) => ({
          id: makeId('opt'),
          label: label.trim().slice(0, 16),
          color: OPTION_COLORS[oi % OPTION_COLORS.length],
        }));
    }
    return schema;
  });
  const now = new Date().toISOString();
  const rawRecords = Array.isArray(parsed.records) ? parsed.records : [];
  const records = rawRecords.slice(0, 10).map((item) => {
    const row = (item ?? {}) as Record<string, unknown>;
    const values: Record<string, CellValue> = {};
    for (const field of fields) {
      values[field.id] = coerceValue(field, row[field.name], members, true);
    }
    return { id: makeId('rec'), values, comments: [], createdAt: now, updatedAt: now };
  });
  const gridViewId = makeId('v');
  const firstSelect = fields.find((f) => f.type === 'select');
  const firstDate = fields.find((f) => f.type === 'date' || f.type === 'dateRange');
  const views: DataTable['views'] = [
    {
      id: gridViewId,
      name: '表格视图',
      type: 'grid',
      hiddenFieldIds: [],
      fieldOrder: fields.map((f) => f.id),
      filters: [],
      filterConjunction: 'and',
      sorts: [],
      groupByFieldId: null,
      rowHeight: 'medium',
      freezeFirstCol: true,
      aggregations: { [fields[0].id]: 'count' },
    },
  ];
  if (firstSelect) {
    views.push({
      id: makeId('v'),
      name: '看板视图',
      type: 'kanban',
      hiddenFieldIds: [],
      fieldOrder: fields.map((f) => f.id),
      filters: [],
      filterConjunction: 'and',
      sorts: [],
      groupByFieldId: null,
      rowHeight: 'medium',
      freezeFirstCol: true,
      kanbanGroupByFieldId: firstSelect.id,
      kanbanVisibleFieldIds: fields
        .filter((f) => !f.isPrimary && f.id !== firstSelect.id)
        .slice(0, 4)
        .map((f) => f.id),
      aggregations: {},
    });
  }
  if (firstDate) {
    views.push({
      id: makeId('v'),
      name: '日历视图',
      type: 'calendar',
      hiddenFieldIds: [],
      fieldOrder: fields.map((f) => f.id),
      filters: [],
      filterConjunction: 'and',
      sorts: [],
      groupByFieldId: null,
      rowHeight: 'medium',
      freezeFirstCol: true,
      calendarDateFieldId: firstDate.id,
      calendarMode: 'month',
      aggregations: {},
    });
  }
  return {
    id: makeId('tbl'),
    name:
      typeof parsed.name === 'string' && parsed.name.trim()
        ? parsed.name.trim().slice(0, 24)
        : 'AI 生成数据表',
    icon: 'table',
    description:
      typeof parsed.description === 'string' ? parsed.description.trim().slice(0, 120) : '',
    fields,
    records,
    views,
    activeViewId: gridViewId,
  };
}

/** Coerce a model-produced raw value into a cell value for `field`. */
function coerceValue(
  field: FieldSchema,
  rawVal: unknown,
  members: TeamMember[] = [],
  fillDefault = false
): CellValue {
  if (rawVal === undefined || rawVal === null || rawVal === '') {
    if (!fillDefault) return field.type === 'checkbox' ? false : null;
    if (field.type === 'checkbox') return false;
    if (field.type === 'progress') return 0;
    return '';
  }
  if (field.type === 'select') {
    const opts = field.options ?? [];
    const s = String(rawVal).trim();
    const matched = opts.find(
      (o) => o.label === s || o.id === s || o.label.includes(s) || s.includes(o.label)
    );
    return matched ? matched.id : fillDefault && opts.length ? opts[0].id : null;
  }
  if (field.type === 'multiSelect') {
    const opts = field.options ?? [];
    const arr = Array.isArray(rawVal)
      ? rawVal
      : String(rawVal)
          .split(/[,，、;；]/)
          .map((x) => x.trim())
          .filter(Boolean);
    return arr
      .map((lbl) => opts.find((o) => o.label === String(lbl).trim() || o.id === String(lbl).trim())?.id)
      .filter((x): x is string => Boolean(x));
  }
  if (field.type === 'owner' && members.length > 0) {
    const m = members.find((mem) => mem.name === String(rawVal).trim());
    return m ? m.id : members[0].id;
  }
  if (field.type === 'number' || field.type === 'rating' || field.type === 'progress') {
    const cleaned = typeof rawVal === 'string' ? rawVal.replace(/[^\d.-]/g, '') : rawVal;
    const num = Number(cleaned);
    if (!Number.isFinite(num)) return null;
    if (field.type === 'rating') return Math.max(0, Math.min(5, Math.round(num)));
    if (field.type === 'progress') return Math.max(0, Math.min(100, Math.round(num)));
    return num;
  }
  if (field.type === 'checkbox') {
    if (typeof rawVal === 'boolean') return rawVal;
    const s = String(rawVal).trim().toLowerCase();
    return s === 'true' || s === '1' || s === '是' || s === '已完成' || s === 'yes';
  }
  if (field.type === 'date') {
    const s = String(rawVal).trim();
    const m = s.match(/(\d{4})[-/年](\d{1,2})[-/月](\d{1,2})/);
    return m ? `${m[1]}-${m[2].padStart(2, '0')}-${m[3].padStart(2, '0')}` : s.slice(0, 10);
  }
  return String(rawVal).trim();
}

export async function extractRecordWithAIApi(
  text: string,
  fields: FieldSchema[]
): Promise<{ values: Record<string, CellValue> }> {
  const editable = fields.filter(
    (f) =>
      !['formula', 'lookup', 'autoNumber', 'createdAt', 'updatedAt', 'attachment', 'ai', 'relation', 'owner', 'dateRange'].includes(f.type)
  );
  const schemaDesc = editable.map((f) => ({
    id: f.id,
    name: f.name,
    type: f.type,
    ...(f.options?.length ? { options: f.options.map((o) => o.label) } : {}),
  }));
  const raw = await aiChat(
    `你是多维表格智能录表助手。请从用户粘贴的文本中提取结构化字段值，只输出纯 JSON 对象（不要解释、不要代码块），键必须使用给定的字段 id。
今天日期：${new Date().toISOString().slice(0, 10)}
可用字段 schema：
${JSON.stringify(schemaDesc, null, 2)}
规则：
1. 若文本未提及某字段，请省略或填 null，不要臆造。
2. select 填匹配的 option label，multiSelect 填 option label 数组。
3. date 严格使用 YYYY-MM-DD 格式。
4. number/rating/progress 填数字，checkbox 填布尔值。`,
    text.slice(0, 6000),
    { temperature: 0.1, maxTokens: 1024 }
  );
  const parsed = extractJsonObject(raw);
  if (!parsed) throw new Error('AI 返回内容无法解析为合法 JSON，请精简文本后重试。');
  const values: Record<string, CellValue> = {};
  for (const field of editable) {
    const candidate = parsed[field.id] !== undefined ? parsed[field.id] : parsed[field.name];
    if (candidate === undefined) continue;
    const coerced = coerceValue(field, candidate);
    if (coerced !== null) values[field.id] = coerced;
  }
  return { values };
}

const VALID_FILTER_OPERATORS = new Set([
  'contains',
  'notContains',
  'equals',
  'notEquals',
  'isEmpty',
  'isNotEmpty',
  'gt',
  'lt',
]);

export async function queryTableWithAIApi(params: {
  question: string;
  fields: FieldSchema[];
  sampleRecords: Array<Record<string, unknown>>;
}): Promise<{ answer: string; filters: FilterRule[]; sorts: SortRule[] }> {
  const fieldMeta = params.fields.map((f) => ({
    id: f.id,
    name: f.name,
    type: f.type,
    ...(f.options?.length ? { options: f.options.map((o) => ({ id: o.id, label: o.label })) } : {}),
  }));
  const raw = await aiChat(
    `你是多维表格自然语言查询与分析助手。根据字段定义与记录摘要回答用户问题，并在适合时给出可一键应用的筛选(filters)与排序(sorts)规则。
必须只输出纯 JSON 对象（不要代码块、不要额外文字）：
{
  "answer": "用 1-3 句精炼中文直接回答用户问题或统计结论",
  "filters": [
    { "fieldId": "字段id", "operator": "contains|notContains|equals|notEquals|isEmpty|isNotEmpty|gt|lt", "value": "字符串值" }
  ],
  "sorts": [
    { "fieldId": "字段id", "direction": "asc|desc" }
  ]
}
注意：select 字段筛选 value 必须使用对应 option 的 id；若无需筛选或排序，返回空数组 []。`,
    [
      `用户问题：${params.question.slice(0, 600)}`,
      '',
      `字段定义：${JSON.stringify(fieldMeta)}`,
      '',
      `记录摘要（共 ${params.sampleRecords.length} 条）：`,
      JSON.stringify(params.sampleRecords.slice(0, 80)),
    ].join('\n'),
    { temperature: 0.2, maxTokens: 1024 }
  );
  const parsed = extractJsonObject(raw);
  if (!parsed) return { answer: raw.slice(0, 500), filters: [], sorts: [] };
  const fieldIds = new Set(params.fields.map((f) => f.id));
  const filters = (Array.isArray(parsed.filters) ? parsed.filters : [])
    .filter((f): f is Record<string, unknown> => Boolean(f && typeof f === 'object'))
    .filter(
      (f) =>
        typeof f.fieldId === 'string' &&
        fieldIds.has(f.fieldId) &&
        typeof f.operator === 'string' &&
        VALID_FILTER_OPERATORS.has(f.operator)
    )
    .slice(0, 6)
    .map((f) => ({
      id: makeId('flt'),
      fieldId: String(f.fieldId),
      operator: String(f.operator) as FilterRule['operator'],
      value: f.value !== undefined && f.value !== null ? String(f.value) : '',
    }));
  const sorts = (Array.isArray(parsed.sorts) ? parsed.sorts : [])
    .filter((s): s is Record<string, unknown> => Boolean(s && typeof s === 'object'))
    .filter((s) => typeof s.fieldId === 'string' && fieldIds.has(s.fieldId))
    .slice(0, 3)
    .map((s) => ({
      id: makeId('srt'),
      fieldId: String(s.fieldId),
      direction: s.direction === 'desc' ? ('desc' as const) : ('asc' as const),
    }));
  return {
    answer:
      typeof parsed.answer === 'string' && parsed.answer.trim()
        ? parsed.answer.trim()
        : '已为你生成对应的筛选与排序建议。',
    filters,
    sorts,
  };
}

export async function cleanFieldWithAIApi(params: {
  instruction: string;
  field: FieldSchema;
  records: Array<{ id: string; currentValue: string; contextText: string }>;
}): Promise<{
  changes: Array<{ recordId: string; proposedValue: CellValue; displayValue: string }>;
}> {
  const limited = params.records.slice(0, 60);
  if (limited.length === 0) return { changes: [] };
  const fieldInfo: Record<string, unknown> = { name: params.field.name, type: params.field.type };
  if (params.field.options?.length) {
    fieldInfo.options = params.field.options.map((o) => o.label);
  }
  const raw = await aiChat(
    `你是多维表格数据清洗与批量分类助手。请根据用户指令，对每条记录的目标字段提出清洗后的新值。
目标字段定义：${JSON.stringify(fieldInfo)}
必须只输出纯 JSON 对象（不要代码块、不要任何解释），格式严格如下：
{
  "items": [
    { "id": "记录id", "value": "清洗后的值" }
  ]
}
规则：
1. 若某条记录无需修改或无法判断，请省略该条记录或保持与当前值一致。
2. select 只能填给定 options 中的某个 label；multiSelect 填 option label 数组。
3. date 严格使用 YYYY-MM-DD 格式。
4. number/rating/progress 填数字，checkbox 填布尔值。`,
    [
      `清洗规则：${params.instruction.slice(0, 500)}`,
      '',
      '待处理记录：',
      JSON.stringify(
        limited.map((r) => ({ id: r.id, current: r.currentValue, context: r.contextText.slice(0, 240) }))
      ),
    ].join('\n'),
    { temperature: 0.1, maxTokens: 2048 }
  );
  const parsed = extractJsonObject(raw);
  if (!parsed || !Array.isArray(parsed.items)) {
    throw new Error('AI 返回的清洗结果无法解析为有效 JSON，请简化规则或减少记录数后重试。');
  }
  const validIds = new Set(limited.map((r) => r.id));
  const currentMap = new Map(limited.map((r) => [r.id, r.currentValue]));
  const changes: Array<{ recordId: string; proposedValue: CellValue; displayValue: string }> = [];
  for (const item of parsed.items) {
    if (!item || typeof item !== 'object') continue;
    const obj = item as Record<string, unknown>;
    const rid = typeof obj.id === 'string' ? obj.id : '';
    if (!rid || !validIds.has(rid)) continue;
    const coerced = coerceValue(params.field, obj.value);
    if (coerced === null) continue;
    let displayValue = '';
    if (params.field.type === 'select' && params.field.options?.length) {
      displayValue = params.field.options.find((o) => o.id === coerced)?.label ?? String(coerced);
    } else if (params.field.type === 'multiSelect' && Array.isArray(coerced)) {
      displayValue = coerced
        .map((id) => params.field.options?.find((o) => o.id === id)?.label ?? id)
        .join('、');
    } else if (params.field.type === 'checkbox') {
      displayValue = coerced ? '是' : '否';
    } else {
      displayValue = String(coerced);
    }
    if (displayValue !== (currentMap.get(rid) ?? '')) {
      changes.push({ recordId: rid, proposedValue: coerced, displayValue });
    }
  }
  return { changes };
}

export async function generateAIDigestApi(params: {
  baseTitle: string;
  tableName: string;
  statsText: string;
  recentRows: string[];
  onDelta?: (text: string) => void;
}): Promise<string> {
  return aiChatStream(
    '你是个人效率助理。请基于多维表格的统计指标和近期记录，输出一份简明清晰的中文工作简报（包含：整体进展、待办/逾期重点、下一步建议），纯文本排版，控制在 250 字以内。',
    [
      `多维表格：${params.baseTitle}`,
      `数据表：${params.tableName}`,
      `统计概览：${params.statsText}`,
      '',
      '记录摘要：',
      params.recentRows.slice(0, 30).join('\n') || '(暂无记录)',
    ].join('\n'),
    { temperature: 0.35, maxTokens: 600, onDelta: params.onDelta }
  );
}

// ---------------------------------------------------------------------------
// Automation / WebDAV / orphan cleanup — all reconnected to
// jm-daemon capabilities (night slice 22).
// ---------------------------------------------------------------------------

/**
 * Automation outbound webhook via jm-daemon (webhooks permission):
 * the daemon signs (HMAC-SHA256), SSRF-checks, retries with
 * backoff and logs the delivery; this resolves after the first
 * attempt settles so the automation UI can report truthfully.
 * Private/loopback targets are refused for app tokens — a local
 * receiver must be allowlisted as a Console subscription instead.
 */
export async function triggerWebhookApi(
  url: string,
  payload: Record<string, unknown>
): Promise<{ ok: boolean; status: number; message: string }> {
  try {
    const data = await request(`/api/projects/${PROJECT}/webhooks/trigger`, {
      method: 'POST',
      body: JSON.stringify({ url, payload, event: 'bitable.automation' }),
    });
    return {
      ok: Boolean(data?.ok),
      status: typeof data?.status === 'number' ? data.status : 0,
      message: data?.message ?? (data?.ok ? '投递成功' : '投递未成功'),
    };
  } catch (e) {
    return {
      ok: false,
      status: 0,
      message: e instanceof Error ? e.message : String(e),
    };
  }
}

/** Rotate the per-base inbound webhook token. The token lives in
 *  the base document (the daemon's public inbound function checks
 *  it), so rotation is just generating a fresh secret the caller
 *  persists into the base; the old one stops matching at once. */
export async function rotateInboundTokenApi(_baseId: string): Promise<string> {
  const bytes = new Uint8Array(24);
  globalThis.crypto.getRandomValues(bytes);
  return (
    'inb_' +
    Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')
  );
}

/** Automation email via jm-daemon SMTP (mail.send permission).
 *  Unconfigured SMTP surfaces the daemon's explicit setup hint. */
export async function sendAutomationEmailApi(params: {
  to: string;
  subject: string;
  text: string;
}): Promise<{ ok: boolean; message: string }> {
  try {
    await request(`/api/projects/${PROJECT}/mail/send`, {
      method: 'POST',
      body: JSON.stringify(params),
    });
    return { ok: true, message: `邮件已发送至 ${params.to}` };
  } catch (e) {
    return {
      ok: false,
      message: e instanceof Error ? e.message : String(e),
    };
  }
}

// Project snapshot backups via jm-daemon (data.backup permission).
// A snapshot covers the whole bitable project (every base +
// attachments), not a single base; `filename` carries the backup
// id the daemon assigned. Restore verifies the package and
// snapshots current state first (reason "pre-restore").

interface DaemonBackup {
  id: string;
  reason: string;
  label: string;
  created_at: number;
  size: number;
}

function toBackupSummary(b: DaemonBackup, baseId = ''): BackupSummary {
  return {
    filename: b.id,
    baseId,
    baseTitle: b.label || '多维表格项目快照',
    reason: b.reason,
    size: b.size,
    createdAt: new Date(b.created_at * 1000).toISOString(),
  };
}

export async function listBackupsApi(): Promise<BackupSummary[]> {
  const data = await request(`/api/projects/${PROJECT}/backups`);
  return ((data?.backups ?? []) as DaemonBackup[]).map((b) => toBackupSummary(b));
}

export async function createBackupApi(
  baseId?: string,
  reason = 'manual'
): Promise<BackupSummary> {
  const data = await request(`/api/projects/${PROJECT}/backups`, {
    method: 'POST',
    body: JSON.stringify({ reason, label: '多维表格手动快照' }),
  });
  return toBackupSummary(data as DaemonBackup, baseId ?? '');
}

export async function restoreBackupApi(filename: string): Promise<BitableBase> {
  await request(
    `/api/projects/${PROJECT}/backups/${encodeURIComponent(filename)}/restore`,
    { method: 'POST' }
  );
  // Whole-project restore: hand back the first base in the
  // restored data (the modal imports it as the current base).
  const docs = await listBaseDocs();
  if (docs.length === 0) throw new Error('恢复完成，但快照中没有多维表格数据');
  return docs[0];
}

export async function deleteBackupApi(filename: string): Promise<void> {
  await request(`/api/projects/${PROJECT}/backups/${encodeURIComponent(filename)}`, {
    method: 'DELETE',
  });
}

export interface WebDavStatus {
  configured: boolean;
  targetOrigin: string | null;
  url?: string;
  username?: string;
  hasPassword?: boolean;
  dir?: string;
  intervalSecs?: number;
  lastSyncAt?: number;
  lastResult?: string;
  envOverride?: boolean;
}

function toWebDavStatus(data: any): WebDavStatus {
  return {
    configured: Boolean(data?.configured),
    targetOrigin: data?.targetOrigin ?? null,
    url: data?.url ?? '',
    username: data?.username ?? '',
    hasPassword: Boolean(data?.has_password),
    dir: data?.dir ?? '',
    intervalSecs: data?.interval_secs ?? 0,
    lastSyncAt: data?.last_sync_at ?? 0,
    lastResult: data?.last_result ?? '',
    envOverride: Boolean(data?.env_override),
  };
}

export async function fetchWebDavStatusApi(): Promise<WebDavStatus | null> {
  const data = await request(`/api/projects/${PROJECT}/backups/webdav`);
  return data ? toWebDavStatus(data) : null;
}

/** Save WebDAV config daemon-side (password stored 0600, never
 *  echoed; empty password keeps the stored one). */
export async function saveWebDavConfigApi(cfg: {
  url: string;
  username: string;
  password: string;
  dir: string;
  intervalSecs: number;
}): Promise<WebDavStatus> {
  const data = await request(`/api/projects/${PROJECT}/backups/webdav`, {
    method: 'PUT',
    body: JSON.stringify({
      url: cfg.url,
      username: cfg.username,
      password: cfg.password,
      dir: cfg.dir,
      interval_secs: cfg.intervalSecs,
    }),
  });
  return toWebDavStatus(data);
}

export async function testWebDavApi(): Promise<{ ok: boolean; message: string }> {
  const data = await request(`/api/projects/${PROJECT}/backups/webdav/test`, {
    method: 'POST',
  });
  return { ok: Boolean(data?.ok), message: data?.message ?? '连接成功' };
}

export async function syncWebDavBackupApi(): Promise<{
  ok: boolean;
  filename: string;
  size: number;
  status: number;
}> {
  const data = await request(`/api/projects/${PROJECT}/backups/webdav/sync`, {
    method: 'POST',
  });
  return {
    ok: Boolean(data?.ok),
    filename: data?.filename ?? '',
    size: data?.size ?? 0,
    status: data?.status ?? 0,
  };
}

export interface WebDavRemoteFile {
  filename: string;
  size: number;
  modified: string;
}

export async function listWebDavRemoteApi(): Promise<WebDavRemoteFile[]> {
  const data = await request(`/api/projects/${PROJECT}/backups/webdav/remote`);
  return (data?.files ?? []) as WebDavRemoteFile[];
}

/** Pull a remote package into the local backup list (restore is
 *  still an explicit separate step in the backups UI). */
export async function pullWebDavBackupApi(
  filename: string
): Promise<{ ok: boolean; filename: string; size: number }> {
  const data = await request(`/api/projects/${PROJECT}/backups/webdav/pull`, {
    method: 'POST',
    body: JSON.stringify({ filename }),
  });
  return { ok: Boolean(data?.ok), filename: data?.filename ?? filename, size: data?.size ?? 0 };
}

/** Download a fresh whole-project snapshot package (.jmbak zip)
 *  — replaces the old dead /api/backups/export-zip link. */
export async function downloadProjectPackageApi(): Promise<void> {
  const created = await createBackupApi(undefined, 'manual');
  const res = await fetch(
    `/api/projects/${PROJECT}/backups/${encodeURIComponent(created.filename)}/download`,
    { credentials: 'same-origin', headers: { ...authHeaders } }
  );
  if (!res.ok) throw new Error(`下载失败 (${res.status})`);
  const blob = await res.blob();
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = `bitable-${created.filename}.jmbak`;
  a.click();
  URL.revokeObjectURL(url);
}

export interface OrphanUploadItem {
  id: string;
  filename: string;
  size: number;
  updatedAt: string;
}

/** Scan daemon-side: files referenced by no document/KV value. */
export async function scanOrphanUploadsApi(): Promise<{
  orphans: OrphanUploadItem[];
  totalBytes: number;
}> {
  const data = await request(`/api/projects/${PROJECT}/files/orphan-scan`, {
    method: 'POST',
  });
  const orphans = ((data?.orphans ?? []) as any[]).map((o) => ({
    id: o.id,
    filename: o.filename,
    size: o.size ?? 0,
    updatedAt:
      typeof o.updatedAt === 'number'
        ? new Date(o.updatedAt * 1000).toISOString()
        : String(o.updatedAt ?? ''),
  }));
  return { orphans, totalBytes: data?.totalBytes ?? 0 };
}

/** Delete scanned orphans by id; the daemon re-scans first and
 *  only deletes ids still unreferenced at confirm time. */
export async function cleanupOrphanUploadsApi(
  ids: string[]
): Promise<{ deleted: number; freedBytes: number }> {
  const data = await request(`/api/projects/${PROJECT}/files/orphan-cleanup`, {
    method: 'POST',
    body: JSON.stringify({ ids }),
  });
  return { deleted: data?.deleted ?? 0, freedBytes: data?.freedBytes ?? 0 };
}
