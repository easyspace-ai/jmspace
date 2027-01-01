// Shared module for bitable backend functions. Entry files in
// functions/*.js import from functions/lib/ with a relative
// specifier; the daemon's QuickJS loader confines imports to
// this app's functions/ directory and hot-reloads edits.
export function computeStats() {
  const bases = base.collection("bases").list();
  const items = bases.map((b) => ({
    id: b.id,
    title: b.title,
    tables: (b.tables || []).map((t) => ({
      id: t.id,
      name: t.name,
      records: (t.records || []).length,
    })),
    recordCount: (b.tables || []).reduce(
      (acc, t) => acc + (t.records || []).length,
      0
    ),
  }));
  return {
    bases: items.length,
    tables: items.reduce((acc, b) => acc + b.tables.length, 0),
    records: items.reduce((acc, b) => acc + b.recordCount, 0),
    items,
  };
}
