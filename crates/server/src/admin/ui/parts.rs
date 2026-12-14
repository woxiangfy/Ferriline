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
        "density": "comfortable",
        "pagination": false,
    }));
    if let Some(empty) = empty {
        node = node.prop("emptyText", empty);
    }
    node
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

/// 贴边抽屉图层（动作对象，不是节点）
///
/// 图层参数写在动作 `props` 里，内容插槽 `{ body, footer }` 写在动作顶层——这一层嵌套
/// 很容易写反，所以固定由这里生成。
pub fn drawer(title: &str, data: Value, body: Vec<Node>, footer: Vec<Node>) -> Value {
    layer("drawer", title, data, body, footer)
}

/// 居中弹窗图层（动作对象）
pub fn dialog(title: &str, data: Value, body: Vec<Node>, footer: Vec<Node>) -> Value {
    layer("dialog", title, data, body, footer)
}

fn layer(kind: &str, title: &str, data: Value, body: Vec<Node>, footer: Vec<Node>) -> Value {
    let mut props = json!({ "title": title });
    if kind == "drawer" {
        // 抽屉默认从右边滑出：编辑表单竖向排列，宽度够放两列网格
        props["placement"] = json!("right");
        props["width"] = json!(460);
    } else {
        props["width"] = json!(520);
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
