// @jmspace/sdk type definitions — hand-maintained alongside
// src/index.js; examples/ is type-checked against this file.

export type JsonValue =
  | null | boolean | number | string
  | JsonValue[] | { [key: string]: JsonValue };
export type JsonObject = { [key: string]: JsonValue };

/** Every SDK failure throws JmError (fetch network errors aside). */
export class JmError extends Error {
  constructor(message: string, opts?: { status?: number; code?: string; body?: unknown });
  name: "JmError";
  /** HTTP status, 0 when not an HTTP failure. */
  status: number;
  /** Daemon machine-readable error code, e.g. "mail_not_configured". */
  code?: string;
  /** Parsed error payload when JSON, raw text otherwise. */
  body?: unknown;
}

export interface ClientOptions {
  /** Daemon origin; default http://127.0.0.1:8787. In a hosted
   *  app page pass location.origin. */
  baseUrl?: string;
  /** Project id — data isolation boundary (usually the app id). */
  project: string;
  /** App capability token, project API key (jm_key_…), or master
   *  token (server-side only). Defaults to window.__JM_APP__.token
   *  inside daemon-hosted app pages. */
  token?: string;
}

export interface Health { status: string; version: string; protocol: number }

// ---- collections query / search -------------------------------------------
export type QueryOp = "eq" | "ne" | "gt" | "gte" | "lt" | "lte" | "contains" | "in";
export interface WhereClause { field: string; op: QueryOp; value: JsonValue }
export interface OrderBy { field: string; dir?: "asc" | "desc" }
export interface QueryOptions {
  where?: WhereClause[]; orderBy?: OrderBy[]; limit?: number; offset?: number;
}
export interface DocumentPage<T = JsonObject> {
  documents: T[]; count: number; limit: number; offset: number;
}
export interface Collection<T = JsonObject> {
  list(): Promise<T[]>;
  get(id: string): Promise<T | null>;
  put(id: string, document: T): Promise<T>;
  create(document: T): Promise<T>;
  delete(id: string): Promise<boolean>;
  query(opts?: QueryOptions): Promise<DocumentPage<T>>;
  search(q: string, opts?: { limit?: number; offset?: number }): Promise<DocumentPage<T>>;
}

// ---- files ------------------------------------------------------------------
export interface UploadedFile { id: string; name: string; size: number; url: string }

// ---- tasks ------------------------------------------------------------------
export interface JobSchedule {
  cron?: string; timezone?: string; interval_secs?: number;
}
export interface JobInput {
  name: string;
  kind: "function" | "crawl";
  schedule?: JobSchedule;
  params?: JsonObject;
  enabled?: boolean;
  max_retries?: number;
  retry_backoff_secs?: number;
  timeout_secs?: number;
}
export interface Job extends JobInput {
  id: string; project: string; source: string;
  next_run_at: number | null; last_run_at: number | null;
}
export interface JobRun {
  id: string; job_id: string; trigger: string; status: string;
  attempt: number; started_at: number; finished_at: number | null;
  log: string; result: JsonValue; error: string | null;
}

// ---- auth -------------------------------------------------------------------
export interface AuthUser { id: string; email: string; role: "admin" | "member" }
export interface AuthConfig {
  require_auth: boolean;
  registration: "open" | "invite" | "closed";
  verify_policy: string;
  mail_configured: boolean;
  oauth_providers: { id: string; label: string; start_url: string }[];
}
export interface RegisterResult {
  user?: AuthUser; session_token?: string;
  email_verification_required?: boolean;
}

// ---- realtime ---------------------------------------------------------------
export type RealtimeKind =
  | "document.created" | "document.updated" | "document.deleted"
  | "kv.set" | "kv.deleted" | "project.restored";
export interface RealtimeEvent {
  id: number; kind: RealtimeKind; project: string;
  collection?: string; doc_id?: string; document?: JsonObject;
  origin?: string; ts_ms: number;
}
export interface RealtimeOptions {
  collections?: string[];
  onEvent?: (ev: RealtimeEvent) => void;
  onResync?: (ev?: unknown) => void;
  onError?: (err: JmError) => void;
  includeSelf?: boolean;
}

// ---- webhooks / mail ----------------------------------------------------------
export interface Webhook {
  id: string; url: string; events: string[]; enabled: boolean;
  created_at: number;
}
export interface WebhookDelivery {
  id: string; webhook_id: string | null; event: string; url: string;
  status: string; attempts: number; last_status: number | null;
  created_at: number;
}
export interface MailSendInput {
  to: string; subject: string; text?: string; html?: string;
  vars?: Record<string, string>;
}
export interface MailLog {
  id: string; to: string; subject: string; status: string;
  error: string | null; created_at: number;
}

// ---- backup -------------------------------------------------------------------
export interface BackupInfo {
  id: string; label: string; reason: string; size: number;
  created_at: number; checksum?: string;
}
export interface BackupSchedule { enabled: boolean; interval_secs: number; keep: number }

// ---- ai -----------------------------------------------------------------------
export interface AiStatus {
  configured: boolean; model: string | null;
  base_url_origin: string | null; has_api_key: boolean;
  provider_hint: string | null;
}
export interface ChatMessage { role: "system" | "user" | "assistant"; content: string }
export interface ChatOptions { temperature?: number; maxTokens?: number; profile?: string }
export interface ChatStreamResult {
  content: string; model: string; profile: string;
  usage: { prompt_tokens?: number; completion_tokens?: number; total_tokens?: number } | null;
}

// ---- client -------------------------------------------------------------------
export interface JmClient {
  project: string;
  health(): Promise<Health>;
  kv: {
    get<T = JsonValue>(key: string): Promise<T | null>;
    set<T = JsonValue>(key: string, value: T): Promise<T>;
    delete(key: string): Promise<boolean>;
    keys(): Promise<string[]>;
  };
  collection<T = JsonObject>(name: string): Collection<T>;
  /** Call an app backend function route (functions/*.js). */
  fn<T = JsonValue>(path: string, opts?: {
    method?: string; body?: JsonValue | string; headers?: Record<string, string>;
  }): Promise<T>;
  tasks: {
    create(job: JobInput): Promise<Job>;
    update(id: string, patch: Partial<JobInput>): Promise<Job>;
    preview(schedule: JobSchedule, count?: number):
      Promise<{ timezone: string; next_runs: number[] }>;
    list(): Promise<Job[]>;
    get(id: string): Promise<Job | null>;
    delete(id: string): Promise<boolean>;
    run(id: string): Promise<JobRun>;
    runs(id: string, limit?: number): Promise<JobRun[]>;
  };
  files: {
    /** dataUrl: "data:<mime>;base64,…" */
    upload(name: string, dataUrl: string): Promise<UploadedFile>;
  };
  auth: {
    config(): Promise<AuthConfig>;
    register(email: string, password: string, inviteCode?: string): Promise<RegisterResult>;
    verifyEmail(token: string): Promise<JsonObject>;
    resendVerification(email: string): Promise<JsonObject>;
    requestPasswordReset(email: string): Promise<JsonObject>;
    confirmPasswordReset(token: string, newPassword: string): Promise<JsonObject>;
    oauthUrl(provider: string, returnTo?: string): string;
    login(email: string, password: string): Promise<AuthUser>;
    logout(): Promise<void>;
    me(): Promise<AuthUser | null>;
    changePassword(currentPassword: string, newPassword: string): Promise<JsonObject>;
  };
  webhooks: {
    list(): Promise<Webhook[]>;
    create(input: { url: string; events: string[]; secret?: string }):
      Promise<{ webhook: Webhook & { secret?: string } }>;
    delete(id: string): Promise<boolean>;
    test(id: string): Promise<JsonObject>;
    deliveries(limit?: number): Promise<WebhookDelivery[]>;
    trigger(url: string, payload: JsonValue,
      opts?: { event?: string; secret?: string }):
      Promise<{ ok: boolean; status: number | null; delivery_id: string; message?: string }>;
  };
  mail: {
    status(): Promise<{ configured: boolean; from?: string }>;
    send(input: MailSendInput): Promise<{ ok: boolean; id: string; status: string }>;
    logs(limit?: number): Promise<MailLog[]>;
  };
  backup: {
    list(): Promise<BackupInfo[]>;
    create(opts?: { label?: string; reason?: string }): Promise<BackupInfo>;
    restore(id: string): Promise<JsonObject>;
    delete(id: string): Promise<boolean>;
    download(id: string): Promise<ArrayBuffer>;
    importPackage(bytes: ArrayBuffer | Uint8Array | Blob): Promise<BackupInfo>;
    schedule(): Promise<BackupSchedule>;
    setSchedule(input: { enabled: boolean; intervalSecs: number; keep: number }):
      Promise<BackupSchedule>;
  };
  realtime: {
    subscribe(opts: RealtimeOptions): { close(): void };
  };
  ai: {
    status(): Promise<AiStatus>;
    chat(messages: ChatMessage[], opts?: ChatOptions): Promise<string>;
    chatStream(messages: ChatMessage[],
      opts?: ChatOptions & { onDelta?: (text: string) => void; signal?: AbortSignal }):
      Promise<ChatStreamResult>;
  };
}

export function createClient(opts: ClientOptions): JmClient;
