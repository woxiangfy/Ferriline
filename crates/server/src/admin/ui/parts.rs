//! 页面共用构造件。
//!
//! 只放「多处要写、且写错会静默失效」的东西：表格、等宽文本、状态标签、单元格堆叠。
//! 业务语义一律留在各页自己的 `pages/*.rs` 里——这里不认识隧道、客户端这些概念。

use serde_json::{Value, json};

use super::node::{Node, text};

/// 全部国家 / 地区码（ISO 3166-1 alpha-2 + XK），供国家名单的自动补全用
///
/// 选项形状按 `autocomplete` 的口径：`title` 是显示文本、`value` 是提交值
/// （内核默认 `itemTitle = "title"` / `itemValue = "value"`，与 `select` 的
/// `label` / `value` 不同，写成 label 会渲染成一列空白选项）。
pub fn country_options() -> Value {
    Value::Array(
        crate::geo::ISO_ALPHA2
            .iter()
            .map(|code| json!({ "title": code, "value": code }))
            .collect(),
    )
}

/// 只读表格：`columns` 显式写出（不猜字段），`items` / `source` 由调用方补
pub fn table(columns: Value, empty: Option<&str>) -> Node {
    let mut node = Node::new("table").props(json!({
        "columns": columns,
        // 表格取密排：comfortable 的行高在 1440 宽下会把十列挤到横向滚动
        "density": "compact",
        "pagination": false,
    }));
    if let Some(empty) = empty {
        node = node.prop("emptyText", empty);
    }
    node
}

/// 列表页的查询表格（本地模式 + 表头弹窗筛选）
///
/// 与 [`table`] 的差别：
///
/// - 筛选全部收进表头弹窗（列级 `filterable` / `searchable`，见各页列定义），
///   不再占用表格上方一整行；
/// - `fillHeight` 走内核默认（`true`）：表头与表尾固定、只滚中间，页面不会因为
///   表格变长而整体滚动；
/// - `content.toolbar` 放刷新与新建按钮（`margin-inline-start: auto`，自动贴右）。
///
/// 数据不过百条，过滤全在前端做，不给后端加查询参数。
pub fn query_table(columns: Value, empty: Option<&str>, toolbar: Vec<Node>) -> Node {
    let mut node = Node::new("query-table").props(json!({
        "columns": columns,
        // 表格取密排：comfortable 的行高在 1440 宽下会把十列挤到横向滚动
        "density": "compact",
        "pagination": false,
    }));
    if let Some(empty) = empty {
        node = node.prop("emptyText", empty);
    }
    if !toolbar.is_empty() {
        node = node.content("toolbar", toolbar);
    }
    node
}

/// 表格工具栏的「刷新」按钮（`refreshPage`：重取当前页 Schema 与页面数据源）
///
/// 全站不自刷新，一律手动刷新。图标只能用 vendor 子集里有的字形
/// （`budding-icons.css` 只带 83 个）。
pub fn refresh_button() -> Node {
    Node::new("button")
        .prop("text", "刷新")
        .prop("variant", "text")
        .prop("size", "small")
        .prop("prependIcon", "mdi-cached")
        .action(json!({ "type": "refreshPage" }))
}

/// 调用目标节点 `reload` 指令的动作对象
///
/// 抽屉里的表格不随 `refreshPage` 重拉自己的 `source`（内核只重建页面节点），
/// 必须按节点 `id` 调 `reload` 指令；节点顶层要写 `id`（[`Node::id`]）。
pub fn invoke_reload(component: &str) -> Value {
    json!({
        "type": "invoke",
        "props": { "component": component, "command": "reload" },
    })
}

/// 抽屉 / 局部表格的「刷新」按钮：触发指定节点的 `reload` 指令
pub fn reload_button(component: &str) -> Node {
    Node::new("button")
        .prop("text", "刷新")
        .prop("variant", "text")
        .prop("size", "small")
        .prop("prependIcon", "mdi-cached")
        .action(invoke_reload(component))
}

/// 表头弹窗里的搜索框（列级 `searchable` 的字段）
///
/// **字段名必须是行字段**：内核把弹窗里的每个字段都当查询条件，在本地模式下按键名取行值
/// 做包含匹配（`_K("text", row[键], 值)`）。保留键 `keywords` 的「整行包含」语义只在内核的
/// `bK` 路径生效（那是上方筛选条的旧形态），出现在 `searchable` 里会被当成一个不存在的
/// 行字段，把所有行都筛掉——所以这里只提供「按行字段搜」，整行搜索请列出具体字段。
pub fn search_field(name: &str, label: &str) -> Value {
    json!({
        "type": "input-text",
        "props": {
            "name": name,
            "label": label,
            "prependInnerIcon": "mdi-magnify",
            "density": "compact",
            "clearable": true,
            "hideDetails": true
        }
    })
}

/// 表头弹窗的多字段面板（`columns[].searchable` 的容器）
///
/// 弹窗里的「清空 / 取消 / 搜索」由内核渲染，这里只排字段，不要自带动作按钮。
pub fn search_panel(fields: Vec<Value>) -> Value {
    Node::new("flex")
        .prop("direction", "column")
        .prop("gap", 8)
        .body(fields.into_iter().map(Node::from).collect::<Vec<_>>())
        .build()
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
        // 内核 Flex 根节点默认带 `mb-4`（16px 下外边距），表格单元格里会把内容
        // 往上顶 8px 并在下方多出空白（同一行各列错位）；1.9.5 起用 `noMargin` 关掉。
        .prop("noMargin", true)
        .style(json!({
            "maxWidth": format!("{max_px}px"),
            "overflow": "hidden",
        }))
        .body(items.into_iter().map(Node::from).collect::<Vec<_>>())
        .build()
}

/// 状态色点 + 文案（比整块 chip 安静）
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
        // 同 [`stack_w`]：用 `noMargin` 关掉 Flex 默认的 `mb-4`，否则单元格内容被顶到上方
        .prop("noMargin", true)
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

/// 表格工具栏的「新建」按钮：图标 + 弹窗
///
/// 新建入口统一在表格工具栏（页头只留页面级动作），动作链里只有打开弹窗一步；
/// 各页差异只有文案、弹窗内容与 `testId`，所以收在这里。
pub fn create_button(text: &str, dialog: Value, test_id: &str) -> Node {
    chain_button(text, json!([dialog]))
        .prop("prependIcon", "mdi-plus")
        .prop("size", "small")
        .test_id(test_id)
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
        // 行操作直接落在表格单元格里：同样用 `noMargin` 关掉 Flex 默认的 `mb-4`
        .prop("noMargin", true)
        .body(items)
}

/// 抽屉里的操作按钮：描边小按钮，一行放得下多个
///
/// 行内按钮一旦超过三个，表格的「操作」列就会把数据列挤扁——所以超过三个的一律收进
/// 「管理」抽屉，在抽屉里用这个按钮排开。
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
    layer("drawer", title, json!(width), data, body, footer, false)
}

/// 按视口百分比取宽的抽屉（如「定时规则」管理要 80% 宽）
///
/// 宽度下发为 `vw`（如 `80vw`）而不是 `80%`：1.9.6 的图层改用 Vuetify `VOverlay`
/// 承载（`VLayerOverlay`），抽屉卡片的父级 `.v-overlay__content` 按内容收缩，
/// 百分数宽度会退化成 `auto`（实测 80% 视口变成约 456px）。`vw` 直接按视口解析，
/// 不依赖父级宽度；上限 `86vw` 仍由内核 `maxWidth` 兜住。
pub fn drawer_pct(
    title: &str,
    percent: u32,
    data: Value,
    body: Vec<Node>,
    footer: Vec<Node>,
) -> Value {
    layer(
        "drawer",
        title,
        json!(format!("{percent}vw")),
        data,
        body,
        footer,
        false,
    )
}

/// 居中弹窗图层（动作对象）
pub fn dialog(title: &str, data: Value, body: Vec<Node>, footer: Vec<Node>) -> Value {
    dialog_w(title, 520, data, body, footer)
}

/// 指定宽度的弹窗
///
/// 弹窗一律 `persistent`（1.9.6 图层属性）：点遮罩或按 Esc 不关闭、只抖动提示，
/// 避免表单填到一半误触丢内容；仍可点右上角 × 或表单里的「取消 / 保存」退出。
pub fn dialog_w(title: &str, width: u32, data: Value, body: Vec<Node>, footer: Vec<Node>) -> Value {
    layer("dialog", title, json!(width), data, body, footer, true)
}

/// 新增 / 修改类抽屉：同样带 `persistent`，防误触关掉填了一半的表单
///
/// 只读 / 管理抽屉（最近连接、管理客户端、差异预览等）仍保持默认，点遮罩或 Esc 可关。
pub fn persistent(mut layer: Value) -> Value {
    if let Some(props) = layer.get_mut("props").and_then(Value::as_object_mut) {
        props.insert("persistent".to_string(), Value::Bool(true));
    }
    layer
}

fn layer(
    kind: &str,
    title: &str,
    width: Value,
    data: Value,
    body: Vec<Node>,
    footer: Vec<Node>,
    persistent: bool,
) -> Value {
    let mut props = json!({ "title": title, "width": width });
    if kind == "drawer" {
        // 抽屉默认从右边滑出：编辑表单竖向排列，宽度够放两列网格
        props["placement"] = json!("right");
    }
    if persistent {
        // 图层动作属性与 title / width / data 同放在 props 里（内核 openLayer 读取）
        props["persistent"] = json!(true);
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

/// 抽屉页脚的「取消 / 保存」按钮（图层 `content.footer`）
///
/// 抽屉表单的提交与取消按钮统一放页脚，不再塞进表单 `content.actions`；
/// 页脚本身右对齐。提交动作由内核按「本图层唯一表单」解析，表单留在正文即可。
pub fn footer_cancel_save(save_text: &str) -> Vec<Node> {
    vec![
        Node::new("button")
            .prop("text", "取消")
            .prop("variant", "outlined")
            .action(close()),
        Node::new("button")
            .prop("text", save_text)
            .prop("color", "primary")
            .action(json!({ "type": "submit" })),
    ]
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

/// 非负整数输入（表单栅格里的半宽字段）
///
/// 用 `input-text` + `type=number` 而不是 `number` 组件：字符串进出，避免 `number`
/// 组件把空初值当 `0` 提交；服务端归一化是唯一裁决者。字段规则挡掉负数与非数字。
/// 需要输入框占位文案的页面在返回值上自行 `.prop("placeholder", …)`。
pub fn number_field(name: &str, label: &str, hint: &str) -> Node {
    half(
        Node::new("input-text")
            .prop("name", name)
            .prop("label", label)
            .prop("type", "number")
            .prop("hint", hint)
            .prop(
                "rules",
                json!({
                    "pattern": { "pattern": "^[0-9]*$", "full": true, "message": "只能填非负整数" },
                }),
            ),
    )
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

/// 支持 `persistentHint` 的文本族字段（1.9.18 目录口径；checkbox 只有 `hint`，switch 两者都无）
pub(crate) const PERSISTENT_HINT_TYPES: &[&str] = &[
    "autocomplete",
    "date",
    "file",
    "input-text",
    "number",
    "radio",
    "select",
    "textarea",
    "time",
];

/// 把所有带 `hint` 的文本族字段的 `persistentHint` 打开
///
/// 文本族字段默认只在**聚焦**时显示 hint（1.9.4 实测，1.9.18 同），说明文字藏着等于没写
/// （「留空 = 不限」「0 = 不限速」这类约束不看说明就一定会填错），所以在 Schema 出口统一打开，而不是在三十多个字段上
/// 各写一遍。checkbox 支持 hint 但无 `persistentHint`，按组件清单白名单只给文本族补；
/// 表格列、`property` 条目这类非节点对象不会有 `hint`。
pub fn show_hints(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let is_text_type = map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|ty| PERSISTENT_HINT_TYPES.contains(&ty));
            let has_hint = is_text_type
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

/// 接入方式标签映射（写入页面节点数据域 `CARRIER_LABELS`，供 [`method_list_expr`] 引用）
pub fn carrier_labels() -> Value {
    json!({
        "wss": "WSS",
        "tls": "TLS",
        "httpupgrade": "HTTP 升级",
        "quic": "QUIC",
        "ws": "明文 WS",
        "tcp": "明文 TCP"
    })
}

/// 接入方式展示表达式（替代旧外壳 `methodList`）
///
/// 数组逐项按作用域里的 `CARRIER_LABELS` 映射后用 ` · ` 连接，多路追加「（N 路）」；
/// 列表为空时回退到 `fallback` 字段（单个值同样按映射转中文，空值返回空串）。
/// 映射放数据域而不是表达式里的对象字面量：静态校验对嵌套花括号的模板提取会误报。
pub fn method_list_expr(list: &str, fallback: Option<&str>) -> String {
    let fallback = match fallback {
        Some(field) => {
            format!("({field} ? ARRAY_JOIN(ARRAY_MAP([{field}], CARRIER_LABELS), '') : '')")
        }
        None => "''".to_string(),
    };
    format!(
        "(LEN({list} || []) ? ARRAY_JOIN(ARRAY_MAP({list}, CARRIER_LABELS), ' · ') + \
         (LEN({list}) > 1 ? '（' + LEN({list}) + ' 路）' : '') : {fallback})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 表格单元格里的 Flex 不能留内核默认的 `mb-4`（16px 下边距）：会把内容上顶、
    /// 行高虚增，并与同行普通文本列错位；统一用 `noMargin: true` 关闭。
    #[test]
    fn cell_stacks_clear_flex_bottom_margin() {
        let col = stack(vec![json!({"type": "text", "props": {"text": "a"}})]);
        assert_eq!(col["props"]["noMargin"], true);
        assert!(col.get("style").is_none());
        let wide = stack_w(vec![json!({"type": "text", "props": {"text": "a"}})], 120);
        assert_eq!(wide["props"]["noMargin"], true);
        assert_eq!(wide["style"]["maxWidth"], "120px");
        assert!(wide["style"].get("marginBottom").is_none());
        let actions = row_actions(vec![Node::new("button")]).build();
        assert_eq!(actions["props"]["noMargin"], true);
        assert!(actions.get("style").is_none());
    }

    #[test]
    fn create_button_opens_dialog_from_on_event() {
        let button = create_button(
            "新建测试",
            json!({ "type": "dialog", "props": { "title": "新建" } }),
            "demo-create",
        )
        .build();
        assert_eq!(button["props"]["text"], "新建测试");
        assert_eq!(button["props"]["prependIcon"], "mdi-plus");
        assert_eq!(button["props"]["size"], "small");
        assert_eq!(button["testId"], "demo-create");
        // 动作链走 onEvent（节点级 action 只收单个动作对象）
        assert_eq!(button["onEvent"]["click"]["actions"][0]["type"], "dialog");
        assert!(button["action"].is_null());
    }

    #[test]
    fn number_field_is_half_width_nonneg_text_input() {
        let field = number_field("max_clients", "客户端总数", "1–100000").build();
        assert_eq!(field["type"], "input-text");
        assert_eq!(field["props"]["type"], "number");
        assert_eq!(field["props"]["name"], "max_clients");
        assert_eq!(field["props"]["hint"], "1–100000");
        assert_eq!(field["props"]["span"], 1);
        assert_eq!(field["props"]["rules"]["pattern"]["pattern"], "^[0-9]*$");
    }

    #[test]
    fn reload_button_invokes_component_reload() {
        let button = reload_button("tunnels-connections-table").build();
        assert_eq!(button["props"]["text"], "刷新");
        assert_eq!(button["action"]["type"], "invoke");
        assert_eq!(
            button["action"]["props"]["component"],
            "tunnels-connections-table"
        );
        assert_eq!(button["action"]["props"]["command"], "reload");
    }
}
