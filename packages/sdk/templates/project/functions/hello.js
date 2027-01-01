// 后端函数示例（QuickJS 沙箱，manifest 权限 "functions"）。
// GET /api/projects/{{APP_ID}}/fn/hello
base.route("GET", "/hello", (req) => {
  const count = base.collection("items").list().length;
  return { message: `后端函数在线，items 共 ${count} 条` };
});
