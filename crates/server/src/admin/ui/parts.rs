//! 页面共用构造件。
//!
//! 只放「多处要写、且写错会静默失效」的东西：表格、等宽文本、状态标签、单元格堆叠。
//! 业务语义一律留在各页自己的 `pages/*.rs` 里——这里不认识隧道、客户端这些概念。

use serde_json::{Value, json};

use super::node::{Node, text};

/// 只读表格：`columns` 显式写出（不猜字段），`items` / `source` 由调用方补
pub fn table(columns: Value, empty: Option<&str>) -> Node {
    let mut node = Node::new("table").props(json!({
        "columns": columns,
        // 经典页的表格是密排的；comfortable 的行高在 1440 宽下会把十列挤到横向滚动
        "density": "compact",
        "pagination": false,
    }));
    if let Some(empty) = empty {
        node = node.prop("emptyText", empty);
    }
    node
}

/// 带本地筛选区的只读表格（`query-table` 的本地模式）
///
/// 与 [`table`] 的差别只有一处：多一个 `content.filter` 插槽。字段名 `keywords` 是关键字
/// （内核对整行所有字符串值做包含匹配），其余字段名按行字段做包含 / 等值匹配
/// （1.9.4 `bK`）；数据不过百条，过滤全在前端做，不给后端加查询参数。
/// `fillHeight: false` 必须显式写——它默认让表格撑满内容区并自带滚动，卡片里会变形。
pub fn filter_table(columns: Value, empty: Option<&str>, filter: Vec<Node>) -> Node {
    let mut node = Node::new("query-table").props(json!({
        "columns": columns,
        "density": "compact",
        "pagination": false,
        "fillHeight": false,
        "filterActionsLayout": "inline",
        "queryText": "搜索",
        "resetText": "清空",
    }));
    if let Some(empty) = empty {
        node = node.prop("emptyText", empty);
    }
    if !filter.is_empty() {
        node = node.content(
            "filter",
            [Node::new("flex")
                .prop("gap", 12)
                .prop("align", "center")
                .prop("wrap", true)
                .body(filter)],
        );
    }
    node
}

/// 筛选区里的关键字输入框
pub fn keyword_field(placeholder: &str) -> Node {
    Node::new("input-text")
        .prop("name", "keywords")
        .prop("placeholder", placeholder)
        // 图标名要带 `mdi-` 前缀：内核把名字原样当类名用（渲染成 `class="magnify mdi"`），
        // 少了前缀就没有字形——按钮还在、图标是空的
        .prop("prependInnerIcon", "mdi-magnify")
        .prop("density", "compact")
        .prop("clearable", true)
        .prop("hideDetails", true)
        .style(json!({ "minWidth": "260px" }))
}

/// 筛选区里的下拉（按行字段等值筛；`clearable` 清空即不过滤）
pub fn filter_select(name: &str, label: &str, items: Value) -> Node {
    Node::new("select")
        .prop("name", name)
        .prop("label", label)
        .prop("items", items)
        .prop("density", "compact")
        .prop("clearable", true)
        .prop("hideDetails", true)
        .style(json!({ "minWidth": "150px" }))
}

/// 筛选区里的下拉，选项来自接口（`itemTitle` / `itemValue` 指到响应行的字段上）
pub fn filter_select_of(
    name: &str,
    label: &str,
    url: &str,
    item_title: &str,
    item_value: &str,
) -> Node {
    filter_select(name, label, Value::String(url.to_string()))
        .prop("itemTitle", item_title)
        .prop("itemValue", item_value)
}

/// 筛选区里的文本框（按行字段做包含匹配；清空即不过滤）
pub fn filter_text(name: &str, label: &str, placeholder: &str) -> Node {
    Node::new("input-text")
        .prop("name", name)
        .prop("label", label)
        .prop("placeholder", placeholder)
        .prop("density", "compact")
        .prop("clearable", true)
        .prop("hideDetails", true)
        .style(json!({ "minWidth": "180px" }))
}

/// 等宽文本（监听地址、动作名这类结构化字符串）
pub fn mono(expr: &str) -> Value {
    text(expr)
        // nowrap：等宽内容多是地址 / 方法名，逐字竖排比截断还难读
        .style(json!({
            "fontFamily": "ui-monospace, SFMono-Regular, Menlo, monospace",
            "whiteSpace": "nowrap",
        }))
        .build()
}

/// 定宽截断的单元格文本
///
/// 表格是自动布局：列宽只是建议值，列一多浏览器会把内容列压到「最小内容宽」——
/// 能换行的文本于是被逐字竖排（流量、来源限制那几列曾经各占 40px 高）。
/// 给内容一个 `maxWidth` + 省略号，列的最小内容宽就等于这个值，列宽才真正可控。
pub fn clip(expr: &str, max_px: u32) -> Value {
    text(expr)
        .prop("truncate", true)
        .style(json!({ "maxWidth": format!("{max_px}px") }))
        .build()
}

/// [`clip`] 的等宽版（地址、长标识）
pub fn clip_mono(expr: &str, max_px: u32) -> Value {
    text(expr)
        .prop("truncate", true)
        .style(json!({
            "maxWidth": format!("{max_px}px"),
            "fontFamily": "ui-monospace, SFMono-Regular, Menlo, monospace",
        }))
        .build()
}

/// [`clip`] 的小字副行版
pub fn clip_muted(expr: &str, max_px: u32) -> Value {
    text(expr)
        .prop("size", "small")
        .prop("truncate", true)
        .style(json!({ "maxWidth": format!("{max_px}px"), "opacity": 0.7 }))
        .build()
}

/// [`clip_muted`] 的条件版：空值不占一行（与 [`muted_if`] 同理）
pub fn clip_muted_if(expr: &str, max_px: u32, cond: &str) -> Value {
    text(expr)
        .prop("size", "small")
        .prop("truncate", true)
        .style(json!({ "maxWidth": format!("{max_px}px"), "opacity": 0.7 }))
        .visible_on(cond)
        .build()
}

/// 带宽度上限的单元格堆叠（主行 + 副行都按同一宽度截断）
pub fn stack_w(items: Vec<Value>, max_px: u32) -> Value {
    Node::new("flex")
        .prop("direction", "column")
        .prop("gap", 0)
        .style(json!({ "maxWidth": format!("{max_px}px"), "overflow": "hidden" }))
        .body(items.into_iter().map(Node::from).collect::<Vec<_>>())
        .build()
}

/// 状态色点 + 文案（经典页的 `tag` 样式，比整块 chip 安静）
pub fn status(value_expr: &str, mapping: Value) -> Value {
    Node::new("status")
        .prop("text", value_expr)
        .prop("mapping", mapping)
        .build()
}

/// 只读键值表（抽屉里的「这台机器是什么」）
pub fn property(items: Value) -> Node {
    Node::new("property")
        .prop("items", items)
        .prop("density", "compact")
        // 「主机 / 版本」这类四字标签在 96px 下会折行
        .prop("labelWidth", 108)
}

/// 小字副行（表格单元格里的第二行）
pub fn muted(expr: &str) -> Value {
    text(expr)
        .prop("size", "small")
        .style(json!({ "opacity": 0.7 }))
        .build()
}

/// 只有条件成立时才渲染的副行
///
/// 空字符串也会占一行高度，导致「有备注的行」与「没备注的行」行高不齐；
/// 用 `visibleOn` 让它在结构上就不存在。
pub fn muted_if(expr: &str, cond: &str) -> Value {
    text(expr)
        .prop("size", "small")
        .style(json!({ "opacity": 0.7 }))
        .visible_on(cond)
        .build()
}

/// 状态标签
///
/// `text_expr` / `color_expr` 都收表达式：状态文案与颜色在同一个三元里各算一次，
/// 比让调用方先算出一个中间值再映射要短。
pub fn chip(text_expr: &str, color_expr: &str) -> Value {
    Node::new("chip")
        .prop("text", text_expr)
        .prop("color", color_expr)
        .prop("variant", "tonal")
        .prop("size", "small")
        .build()
}

/// 把多个节点竖向叠成单元格（主行 + 副行 + 第三行）
///
/// `table` 的 `columns[].body` 只接受**一个**节点，多个元素必须自己包容器。
pub fn stack(items: Vec<Value>) -> Value {
    Node::new("flex")
        .prop("direction", "column")
        .prop("gap", 0)
        .body(items.into_iter().map(Node::from).collect::<Vec<_>>())
        .build()
}

// ---------------------------------------------------------------- 写操作

/// 主操作按钮（页头、弹窗页脚）
///
/// `action` 走节点级能力（[`Node::action`]），**不是** `props.action`——写进 props 就
/// 点了没反应，而且校验器不会报错。
pub fn button(text_expr: &str, action: Value) -> Node {
    Node::new("button")
        .prop("text", text_expr)
        .prop("variant", "flat")
        .prop("color", "primary")
        .action(action)
}

/// 带**动作链**的常规按钮
///
/// [`button`] 的 `action` 只收单个动作对象；两步以上（先确认再请求、请求完刷新）必须挂在
/// `onEvent.click.actions` 上。写错位置不会报错，只会「点了没反应」，所以两种用途各给一个入口。
pub fn chain_button(text_expr: &str, chain: Value) -> Node {
    Node::new("button")
        .prop("text", text_expr)
        .prop("variant", "flat")
        .prop("color", "primary")
        .on("click", json!({ "actions": chain }))
}

/// 行操作按钮：小号文字按钮，一排放在表格最右列
///
/// `chain` 是动作链数组，写在 `onEvent.click.actions` 里——`action` 只收单个动作对象
/// （校验器会报「动作必须是对象」），多步流程必须走事件。
pub fn row_button(text_expr: &str, chain: Value) -> Node {
    Node::new("button")
        .prop("text", text_expr)
        .prop("variant", "text")
        .prop("size", "small")
        .prop("density", "compact")
        // 不许压成一条缝：文字换行会把按钮挤成小圆点（列宽不够时让表格横向滚动）
        .style(json!({ "whiteSpace": "nowrap" }))
        .on("click", json!({ "actions": chain }))
}

/// 行操作按钮组：`table.content.rowActions` 的作用域含 `record` / `index`
pub fn row_actions(items: Vec<Node>) -> Node {
    Node::new("flex")
        .prop("gap", 4)
        .prop("align", "center")
        .prop("justify", "end")
        .prop("wrap", false)
        .body(items)
}

/// 抽屉里的操作按钮：描边小按钮，一行放得下多个
///
/// 行内按钮一旦超过三个，表格的「操作」列就会把数据列挤扁——所以超过三个的一律收进
/// 「管理」抽屉，在抽屉里用这个按钮排开（与经典页 `openClientActions` 同构）。
pub fn tile_button(text_expr: &str, chain: Value) -> Node {
    Node::new("button")
        .prop("text", text_expr)
        .prop("variant", "outlined")
        .prop("size", "small")
        .on("click", json!({ "actions": chain }))
}

/// 抽屉里的一排操作按钮
pub fn tile_actions(items: Vec<Node>) -> Node {
    Node::new("flex")
        .prop("gap", 8)
        .prop("align", "center")
        .prop("wrap", true)
        .body(items)
}

/// 贴边抽屉图层（动作对象，不是节点）
///
/// 图层参数写在动作 `props` 里，内容插槽 `{ body, footer }` 写在动作顶层——这一层嵌套
/// 很容易写反，所以固定由这里生成。
pub fn drawer(title: &str, data: Value, body: Vec<Node>, footer: Vec<Node>) -> Value {
    drawer_w(title, 460, data, body, footer)
}

/// 指定宽度的抽屉（放表格的抽屉要更宽，否则列会被挤成竖排）
pub fn drawer_w(title: &str, width: u32, data: Value, body: Vec<Node>, footer: Vec<Node>) -> Value {
    layer("drawer", title, width, data, body, footer)
}

/// 居中弹窗图层（动作对象）
pub fn dialog(title: &str, data: Value, body: Vec<Node>, footer: Vec<Node>) -> Value {
    dialog_w(title, 520, data, body, footer)
}

/// 指定宽度的弹窗
pub fn dialog_w(title: &str, width: u32, data: Value, body: Vec<Node>, footer: Vec<Node>) -> Value {
    layer("dialog", title, width, data, body, footer)
}

fn layer(
    kind: &str,
    title: &str,
    width: u32,
    data: Value,
    body: Vec<Node>,
    footer: Vec<Node>,
) -> Value {
    let mut props = json!({ "title": title, "width": width });
    if kind == "drawer" {
        // 抽屉默认从右边滑出：编辑表单竖向排列，宽度够放两列网格
        props["placement"] = json!("right");
    }
    if !data.is_null() {
        props["data"] = data;
    }
    json!({
        "type": kind,
        "props": props,
        "content": {
            "body": body.into_iter().map(Node::build).collect::<Vec<_>>(),
            "footer": footer.into_iter().map(Node::build).collect::<Vec<_>>(),
        },
    })
}

/// 确认框动作：用户取消会中止整条动作链（所以不需要写 `onError` 分支）
pub fn confirm(title: &str, content: &str, confirm_text: &str, color: &str) -> Value {
    json!({
        "type": "confirm",
        "props": {
            "title": title,
            "content": content,
            "confirmText": confirm_text,
            "color": color,
        },
    })
}

/// 表单栅格里的半宽字段
///
/// `form.layout = grid` 时字段**缺省占整行**，想要两列必须显式给 `span`。
pub fn half(node: Node) -> Node {
    node.prop("span", 1)
}

/// 关闭当前图层的动作
pub fn close() -> Value {
    json!({ "type": "close" })
}

/// 收尾：关图层 + 刷新页面
///
/// 两条**必须并发**：`close` 一执行就会把所在动作链一起收掉，串行写法里后面的
/// `refreshPage` 永不执行（已在浏览器里验证过）。
pub fn dismiss() -> Value {
    dismiss_layers(1)
}

/// 收尾：关掉**多层**图层 + 刷新页面
///
/// 弹窗上叠弹窗的场景（新建客户端 → 创建成功 → 接入码弹窗叠在上面）需要一次关两层。
/// 依赖一条已核实的内核行为（1.9.4 `parallel` = `Promise.all(actions.map(run))`）：
/// `close` 是同步动作，`parallel` 里多个 `close` 会按数组顺序**同步**依次关掉栈顶图层，
/// 全部执行完才轮到 Vue 卸载节点、才可能置中止位——所以串行 `[close, close, refresh]`
/// 会被第一层关闭打断，并发写法不会。多关一层是无害的：图层栈空了 `close` 直接返回。
pub fn dismiss_layers(layers: usize) -> Value {
    let mut actions = vec![close(); layers.max(1)];
    actions.push(json!({ "type": "refreshPage" }));
    json!({
        "type": "parallel",
        "props": { "actions": actions },
    })
}

/// 把所有带 `hint` 的字段的 `persistentHint` 打开
///
/// 1.9.4 的文本族字段（input-text / number / select / textarea）只在**聚焦**时显示 hint，
/// 而经典页的 `field-hint` 是常显的。说明文字藏着等于没写（「留空 = 不限」「0 = 不限速」
/// 这类约束不看说明就一定会填错），所以在 Schema 出口统一打开，而不是在三十多个字段上
/// 各写一遍。只认带 `type` 的节点：表格列、`property` 条目这类非节点对象不会有 `hint`。
pub fn show_hints(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let has_hint = map.get("type").is_some()
                && map
                    .get("props")
                    .and_then(Value::as_object)
                    .is_some_and(|props| props.get("hint").is_some_and(|hint| !hint.is_null()));
            if has_hint && let Some(Value::Object(props)) = map.get_mut("props") {
                props.insert("persistentHint".to_string(), Value::Bool(true));
            }
            for (_, child) in map.iter_mut() {
                show_hints(child);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(show_hints),
        _ => {}
    }
}

/// 等宽长文本块（接入码这类不可换行就不能读的字符串）
pub fn code_block(expr: &str) -> Node {
    Node::new("card")
        .prop("variant", "outlined")
        .prop("density", "compact")
        .body([text(expr).prop("size", "small").style(json!({
            "fontFamily": "ui-monospace, SFMono-Regular, Menlo, monospace",
            "wordBreak": "break-all",
            "lineHeight": 1.5,
        }))])
}
