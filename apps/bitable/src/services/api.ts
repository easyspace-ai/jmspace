// Bitable app API adapter for the jmspace base.
//
// The old ketable backend (Express + GoatBase) is gone. This app now
// talks only to jm-daemon's generic capabilities, same-origin:
//   - document collections: each BitableBase is one document in the
//     `bases` collection of project `bitable`
//   - files: attachment uploads
//   - health
// AI / automations webhook / backups / WebDAV are not provided by
// the base yet; those calls fail with an explicit "not configured"
// error instead of pretending to succeed (see apps/bitable/README).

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

async function request(path: string, options: RequestInit = {}): Promise<any> {
  const res = await fetch(path, {
    ...options,
    headers: { 'Content-Type': 'application/json', ...authHeaders },
  });
  if (res.status === 404) return null;
  if (!res.ok) {
    const data = await res.json().catch(() => ({}));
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
// Not yet provided by the base: explicit not-configured degradation.
// ---------------------------------------------------------------------------

const NOT_CONFIGURED = '底座尚未提供此能力（AI/自动化/备份待接入 jm-daemon）';

export interface AIStatus {
  configured: boolean;
  baseUrlOrigin: string | null;
  model: string | null;
  hasApiKey: boolean;
  providerHint: string;
}

export async function fetchAIStatus(): Promise<AIStatus | null> {
  return {
    configured: false,
    baseUrlOrigin: null,
    model: null,
    hasApiKey: false,
    providerHint: NOT_CONFIGURED,
  };
}

export async function generateAICellApi(_params: {
  mode: string;
  prompt: string;
  contextText: string;
  signal?: AbortSignal;
}): Promise<string> {
  throw new Error(NOT_CONFIGURED);
}

export async function createTableWithAIApi(
  _prompt: string,
  _members: TeamMember[]
): Promise<DataTable> {
  throw new Error(NOT_CONFIGURED);
}

export async function testAIConnectionApi(): Promise<{
  ok: boolean;
  latencyMs: number;
  model: string | null;
  reply: string;
}> {
  throw new Error(NOT_CONFIGURED);
}

export async function generateAIFormulaApi(
  _instruction: string,
  _fieldNames: string[]
): Promise<string> {
  throw new Error(NOT_CONFIGURED);
}

export async function extractRecordWithAIApi(
  _text: string,
  _fields: FieldSchema[]
): Promise<{ values: Record<string, CellValue> }> {
  throw new Error(NOT_CONFIGURED);
}

export async function queryTableWithAIApi(_params: {
  question: string;
  fields: FieldSchema[];
  sampleRecords: Array<Record<string, unknown>>;
}): Promise<{ answer: string; filters: FilterRule[]; sorts: SortRule[] }> {
  throw new Error(NOT_CONFIGURED);
}

export async function cleanFieldWithAIApi(_params: {
  instruction: string;
  field: FieldSchema;
  records: Array<{ id: string; currentValue: string; contextText: string }>;
}): Promise<{
  changes: Array<{ recordId: string; proposedValue: CellValue; displayValue: string }>;
}> {
  throw new Error(NOT_CONFIGURED);
}

export async function generateAIDigestApi(_params: {
  baseTitle: string;
  tableName: string;
  statsText: string;
  recentRows: string[];
}): Promise<string> {
  throw new Error(NOT_CONFIGURED);
}

export async function triggerWebhookApi(
  _url: string,
  _payload: Record<string, unknown>
): Promise<{ ok: boolean; status: number; message: string }> {
  return { ok: false, status: 501, message: NOT_CONFIGURED };
}

export async function rotateInboundTokenApi(_baseId: string): Promise<string> {
  throw new Error(NOT_CONFIGURED);
}

export async function listBackupsApi(): Promise<BackupSummary[]> {
  return [];
}

export async function createBackupApi(
  _baseId?: string,
  _reason = 'manual'
): Promise<BackupSummary> {
  throw new Error(NOT_CONFIGURED);
}

export async function restoreBackupApi(_filename: string): Promise<BitableBase> {
  throw new Error(NOT_CONFIGURED);
}

export async function deleteBackupApi(_filename: string): Promise<void> {
  throw new Error(NOT_CONFIGURED);
}

export interface WebDavStatus {
  configured: boolean;
  targetOrigin: string | null;
}

export async function fetchWebDavStatusApi(): Promise<WebDavStatus | null> {
  return { configured: false, targetOrigin: null };
}

export async function syncWebDavBackupApi(): Promise<{
  ok: boolean;
  filename: string;
  size: number;
  status: number;
}> {
  throw new Error(NOT_CONFIGURED);
}

export interface OrphanUploadItem {
  filename: string;
  size: number;
  updatedAt: string;
}

export async function scanOrphanUploadsApi(): Promise<{
  orphans: OrphanUploadItem[];
  totalBytes: number;
}> {
  return { orphans: [], totalBytes: 0 };
}

export async function cleanupOrphanUploadsApi(
  _filenames: string[]
): Promise<{ deleted: number; freedBytes: number }> {
  throw new Error(NOT_CONFIGURED);
}
