// Seed data for the bitable app on jmspace.
//
// The upstream ketable repo references this module but does not ship
// it, so this is a fresh minimal seed: one project table with a few
// records, enough to prove the app + daemon data path end to end.
// `createEmptyBase` is used by the api adapter when the user creates
// a new base (the old Express backend used to do this server-side).

import type { AttachmentValue, BitableBase, DataTable, TableView, TeamMember } from '../types';

export const PRESET_ATTACHMENTS: AttachmentValue[] = [];

const now = () => new Date().toISOString();

export const SEED_MEMBERS: TeamMember[] = [
  { id: 'member-me', name: '我', role: '所有者', color: '#3370FF', initials: '我' },
];

function gridView(id: string, fieldIds: string[]): TableView {
  return {
    id,
    name: '表格视图',
    type: 'grid',
    hiddenFieldIds: [],
    fieldOrder: fieldIds,
    filters: [],
    filterConjunction: 'and',
    sorts: [],
    groupByFieldId: null,
    rowHeight: 'medium',
    freezeFirstCol: true,
    aggregations: {},
  };
}

export function createEmptyTable(name = '数据表'): DataTable {
  const stamp = Date.now().toString(36);
  const titleId = `field-title-${stamp}`;
  const statusId = `field-status-${stamp}`;
  const viewId = `view-grid-${stamp}`;
  return {
    id: `table-${stamp}`,
    name,
    icon: 'table',
    description: '',
    fields: [
      { id: titleId, name: '标题', type: 'text', width: 260, isPrimary: true },
      {
        id: statusId,
        name: '状态',
        type: 'select',
        width: 140,
        options: [
          { id: 'opt-todo', label: '待处理', color: 'slate' },
          { id: 'opt-doing', label: '进行中', color: 'blue' },
          { id: 'opt-done', label: '已完成', color: 'emerald' },
        ],
      },
    ],
    records: [],
    views: [gridView(viewId, [titleId, statusId])],
    activeViewId: viewId,
  };
}

export function createEmptyBase(title: string): BitableBase {
  const table = createEmptyTable();
  return {
    id: `base-${Date.now().toString(36)}`,
    title: title || '新建多维表格',
    isStarred: false,
    activeTableId: table.id,
    members: structuredClone(SEED_MEMBERS),
    tables: [table],
    trash: [],
    activityLogs: [],
    automations: [],
    updatedAt: now(),
  };
}

const seedTable: DataTable = {
  id: 'table-tasks',
  name: '项目任务',
  icon: 'tasks',
  description: 'jmspace 底座验证用的种子表，数据存在 jm-daemon 里',
  fields: [
    { id: 'field-title', name: '任务', type: 'text', width: 280, isPrimary: true },
    {
      id: 'field-status',
      name: '状态',
      type: 'select',
      width: 140,
      options: [
        { id: 'opt-todo', label: '待处理', color: 'slate' },
        { id: 'opt-doing', label: '进行中', color: 'blue' },
        { id: 'opt-done', label: '已完成', color: 'emerald' },
      ],
    },
    { id: 'field-owner', name: '负责人', type: 'owner', width: 140 },
    { id: 'field-due', name: '截止日期', type: 'date', width: 150 },
    { id: 'field-progress', name: '进度', type: 'progress', width: 160 },
  ],
  records: [
    {
      id: 'record-1',
      values: {
        'field-title': '把多维表格搬到底座上',
        'field-status': 'opt-doing',
        'field-owner': 'member-me',
        'field-due': '2027-01-15',
        'field-progress': 60,
      },
      comments: [],
      createdAt: now(),
      updatedAt: now(),
    },
    {
      id: 'record-2',
      values: {
        'field-title': '验证数据重启后还在',
        'field-status': 'opt-todo',
        'field-owner': 'member-me',
        'field-progress': 0,
      },
      comments: [],
      createdAt: now(),
      updatedAt: now(),
    },
    {
      id: 'record-3',
      values: {
        'field-title': '去掉 Express + GoatBase 后端',
        'field-status': 'opt-done',
        'field-owner': 'member-me',
        'field-progress': 100,
      },
      comments: [],
      createdAt: now(),
      updatedAt: now(),
    },
  ],
  views: [
    gridView('view-grid', ['field-title', 'field-status', 'field-owner', 'field-due', 'field-progress']),
    {
      ...gridView('view-kanban', ['field-title', 'field-status', 'field-owner']),
      name: '看板视图',
      type: 'kanban',
      kanbanGroupByFieldId: 'field-status',
    },
  ],
  activeViewId: 'view-grid',
};

export const SEED_BASE: BitableBase = {
  id: 'base-seed',
  title: '产品研发与项目协作',
  isStarred: true,
  activeTableId: seedTable.id,
  members: structuredClone(SEED_MEMBERS),
  tables: [seedTable],
  trash: [],
  activityLogs: [],
  automations: [],
  updatedAt: now(),
};
