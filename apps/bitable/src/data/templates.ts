// Table templates. Upstream ketable references this module but does
// not ship it; these are fresh minimal templates for the jmspace port.

import type { DataTable, OptionColorKey } from '../types';
import { createEmptyTable } from './seedData';

export interface TableTemplate {
  id: string;
  name: string;
  category: string;
  description: string;
  accent: OptionColorKey;
  fieldCount: number;
  recordCount: number;
  build: () => DataTable;
}

export const TABLE_TEMPLATES: TableTemplate[] = [
  {
    id: 'tpl-tasks',
    name: '任务跟踪',
    category: '项目管理',
    description: '标题 + 状态的极简任务表，适合快速起步。',
    accent: 'blue',
    fieldCount: 2,
    recordCount: 0,
    build: () => createEmptyTable('任务跟踪'),
  },
  {
    id: 'tpl-blank',
    name: '空白数据表',
    category: '通用',
    description: '一张只有标题和状态字段的空白表，自己往上加字段。',
    accent: 'slate',
    fieldCount: 2,
    recordCount: 0,
    build: () => createEmptyTable('数据表'),
  },
];
