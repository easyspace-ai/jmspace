// Bitable app API adapter for the jmspace base.
//
// The old ketable backend (Express + GoatBase) is gone. This app now
// talks only to jm-daemon's generic capabilities, same-origin:
//   - document collections: each BitableBase is one document in the
//     `bases` collection of project `bitable`
//   - files: attachment uploads
//   - health
// AI goes through the daemon AI gateway (ai.chat permission).
// Automations webhook / backups / WebDAV are not provided by the
// base yet; those calls fail with an explicit "not configured"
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
  options?: { temperature?: number; maxTokens?: number; signal?: AbortSignal }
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
    throw new Error(data.error || `AI 网关请求失败 (${res.status})`);
  }
  const content = String(data.content ?? '').trim();
  if (!content) throw new Error('AI 接口未返回有效文本内容');
  return content;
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
}): Promise<string> {
  return aiChat(
    '你是个人效率助理。请基于多维表格的统计指标和近期记录，输出一份简明清晰的中文工作简报（包含：整体进展、待办/逾期重点、下一步建议），纯文本排版，控制在 250 字以内。',
    [
      `多维表格：${params.baseTitle}`,
      `数据表：${params.tableName}`,
      `统计概览：${params.statsText}`,
      '',
      '记录摘要：',
      params.recentRows.slice(0, 30).join('\n') || '(暂无记录)',
    ].join('\n'),
    { temperature: 0.35, maxTokens: 600 }
  );
}

// ---------------------------------------------------------------------------
// Not yet provided by the base: explicit not-configured degradation.
// ---------------------------------------------------------------------------

const NOT_CONFIGURED = '底座尚未提供此能力（自动化/备份待接入 jm-daemon）';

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
