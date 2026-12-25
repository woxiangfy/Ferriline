//! 极简 Schema 构造器。
//!
//! 只解决一件事：少写嵌套 `json!`，并保证「组件属性进 `props`、节点级能力留顶层」这条分层
//! 不被写错。**不做二次抽象**——不引入「Schema DSL 编译器」，那会变成第三套要维护的元语言
//! （见 `docs/implementation-plan/16-ui-sdui/01-design.md` §3.1）。

use serde_json::{Map, Value, json};

/// 一个 Schema 节点：`{ type, props, body, content, source, onEvent, visibleOn, testId }`
#[derive(Debug, Clone)]
pub struct Node(Value);

impl Node {
    /// 新建节点；`kind` 是渲染器类型（内置写裸名，第三方写 `vendor:type`）
    pub fn new(kind: &str) -> Self {
        Node(json!({ "type": kind }))
    }

    /// 单个组件属性
    pub fn prop(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.props_map().insert(key.to_string(), value.into());
        self
    }

    /// 批量组件属性（与 [`Self::prop`] 等价，省一次借用）
    pub fn props(mut self, value: Value) -> Self {
        if let Value::Object(extra) = value {
            self.props_map().extend(extra);
        }
        self
    }

    /// 子节点（`body` 是节点级字段，不进 `props`）
    pub fn body<I>(mut self, children: I) -> Self
    where
        I: IntoIterator<Item = Node>,
    {
        let list: Vec<Value> = children.into_iter().map(Node::build).collect();
        if let Value::Object(map) = &mut self.0 {
            map.insert("body".to_string(), Value::Array(list));
        }
        self
    }

    /// 节点级 `items`（`tabs` / `collapse` / `steps` 的条目数组）
    ///
    /// 条目形状是 `{ key?, label?, body }`：`label` 是标签文案，`body` 是**子节点数组**。
    /// 它不能写进 `props.items`（1.9.4 已迁到节点级，写进 props 会直接编译报错）。
    pub fn items(mut self, value: Value) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("items".to_string(), value);
        }
        self
    }

    /// 具名插槽（`content.body` / `content.actions` / `content.tabs` …）
    pub fn content<I>(mut self, slot: &str, children: I) -> Self
    where
        I: IntoIterator<Item = Node>,
    {
        let list: Vec<Value> = children.into_iter().map(Node::build).collect();
        if let Value::Object(map) = &mut self.0 {
            let entry = map
                .entry("content")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(slots) = entry {
                slots.insert(slot.to_string(), Value::Array(list));
            }
        }
        self
    }

    /// 只读数据源：`source` 结果写进本节点数据域，子节点用 `${字段}` 读
    ///
    /// 不写 `write`——缺省就是「对象合并、数组落 `items`、标量落 `value`」，
    /// 而 `write: false` 恰恰是**不写数据域**（只保留加载状态），别写反了。
    pub fn source(mut self, url: impl Into<String>) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("source".to_string(), json!({ "url": url.into() }));
        }
        self
    }

    /// 完整数据源配置（需要 `method` / `params` 等字段时用）
    pub fn source_with(mut self, source: Value) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("source".to_string(), source);
        }
        self
    }

    /// 节点主行为（`action`，也是**节点级能力**：写进 `props` 不生效）
    ///
    /// 接受单个动作对象或动作链数组；行操作按钮、页头按钮都靠它。
    pub fn action(mut self, value: Value) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("action".to_string(), value);
        }
        self
    }

    /// 表达式数据域（`data`：**节点级**能力，不进 `props`）
    ///
    /// 内核表单等组件对 `data` 先求值再合并进初值（`Form` 组件的合并顺序：
    /// `data` → `initialValues`）；`initialValues` 只接受**字面量对象**——
    /// 它对原始值做 `typeof == 'object'` 检查，字符串表达式会被直接跳过。
    pub fn data(mut self, value: Value) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("data".to_string(), value);
        }
        self
    }

    /// 节点级 `dataExp`：表达式**按值求值**后并入节点作用域
    ///
    /// 与 [`Self::data`] 的分工（1.9.4 内核 `deriveScope`）：
    ///
    /// - `data` 是原样键值对，字符串不会被求值。但 Form 组件自己会再求值一次
    ///   `schema.data` 当时刻的快照当**初始值**——只在图层这类「数据同步可得」的场景成立；
    /// - `dataExp` 由内核作用域层求值并**响应式**地并入节点作用域，页面级 source 的数据
    ///   晚到也能补上：表单字段的值回退链第一级就是「数据域同名标识符」。
    ///
    /// 所以：弹窗 / 抽屉里数据同步可得时用 `data`（可写成单条字符串表达式）；
    /// 页面等依赖异步 source 的表单用 `dataExp`——`data` 的快照在 setup 取，
    /// 早于 source 到达时会被写死为空，`visibleOn` 挡不住 setup。
    /// 事件模式提交还要对没动过的字段做初值回退（`values` 只含 dirty 字段）。
    pub fn data_exp(mut self, value: Value) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("dataExp".to_string(), value);
        }
        self
    }

    /// 节点数据域 `data.items`：表格行 / 选择类组件的**静态字面量选项**
    ///
    /// Budding 1.9.7 起 `table` / `query-table` / `list` / `record-list` /
    /// `virtual-list` / `each` / `select` / `radio` / `checkbox` / `autocomplete` /
    /// `transfer` 不再读 `props.items`（lint 报 `ITEMS_PROP_LEGACY`），统一从节点
    /// 数据域的约定键 `items` 读取；远程选项 / 行仍走节点顶层 `source`。
    pub fn data_items(self, items: Value) -> Self {
        self.merge_data_field("data", "items", items)
    }

    /// 节点数据域 `dataExp.items`：行 / 选项来自**表达式**（页面 source 的 `${items}`、
    /// 本地过滤 helper 等），按值求值后并入作用域
    pub fn data_exp_items(self, expr: &str) -> Self {
        self.merge_data_field("dataExp", "items", json!(expr))
    }

    /// 往 `data` / `dataExp` 里合并单个键，保留已有键（不和 [`Self::data`] 互踩）
    fn merge_data_field(mut self, field: &str, key: &str, value: Value) -> Self {
        if let Value::Object(map) = &mut self.0 {
            let entry = map
                .entry(field.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(data) = entry {
                data.insert(key.to_string(), value);
            }
        }
        self
    }

    /// 事件动作：`onEvent: { click: [...] }`
    pub fn on(mut self, event: &str, actions: Value) -> Self {
        if let Value::Object(map) = &mut self.0 {
            let entry = map
                .entry("onEvent")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(events) = entry {
                events.insert(event.to_string(), actions);
            }
        }
        self
    }

    /// 节点级内联样式（**不是** `props.style`——写进 props 不会生效，校验器会报
    /// `NODE_CAPABILITY_IN_PROPS`）
    pub fn style(mut self, value: Value) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("style".to_string(), value);
        }
        self
    }

    /// 条件渲染（表达式）
    pub fn visible_on(mut self, expr: &str) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("visibleOn".to_string(), Value::String(expr.to_string()));
        }
        self
    }

    /// 节点标识（顶层 `id`）：`invoke` / `dispatchEvent` 用它在全局组件表里寻址
    pub fn id(mut self, id: &str) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("id".to_string(), Value::String(id.to_string()));
        }
        self
    }

    /// 稳定的自动化测试标识（渲染成 `data-testid`，E2E 不靠文案定位）
    pub fn test_id(mut self, id: &str) -> Self {
        if let Value::Object(map) = &mut self.0 {
            map.insert("testId".to_string(), Value::String(id.to_string()));
        }
        self
    }

    fn props_map(&mut self) -> &mut Map<String, Value> {
        let map = match &mut self.0 {
            Value::Object(map) => map,
            _ => unreachable!("Node 一定是对象"),
        };
        if !map.get("props").is_some_and(Value::is_object) {
            map.insert("props".to_string(), Value::Object(Map::new()));
        }
        match map.get_mut("props") {
            Some(Value::Object(props)) => props,
            _ => unreachable!("上一行刚保证过"),
        }
    }

    pub fn build(self) -> Value {
        self.0
    }
}

/// 把已经 `build()` 过的节点装回 `Node`
///
/// 单元格插槽这类「先算出一个 `Value`、再当子节点用」的地方需要它；
/// 有了它就不必为了凑类型而把整棵子树先降级成 `json!` 再手写。
impl From<Value> for Node {
    fn from(value: Value) -> Self {
        Node(value)
    }
}

/// 纯文本节点（`text` 的 `text` 属性支持 `${表达式}`）
pub fn text(content: impl Into<String>) -> Node {
    Node::new("text").prop("text", content.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn props_and_node_level_fields_do_not_mix() {
        let node = Node::new("table")
            .prop("perPage", 20)
            .source("/api/clients")
            .test_id("clients-table")
            .build();
        assert_eq!(node["props"]["perPage"], 20);
        assert_eq!(node["source"]["url"], "/api/clients");
        assert_eq!(node["testId"], "clients-table");
        // 节点级能力不能漏进 props
        assert!(node["props"].get("source").is_none());
        assert!(node["props"].get("testId").is_none());
    }

    #[test]
    fn id_is_node_level_for_component_invoke() {
        let node = Node::new("query-table")
            .id("tunnels-connections-table")
            .build();
        assert_eq!(node["id"], "tunnels-connections-table");
        assert!(node["props"].get("id").is_none());
    }

    #[test]
    fn content_slots_merge() {
        let node = Node::new("admin")
            .content("body", [Node::new("outlet")])
            .content("tabs", [Node::new("page-tabs")])
            .build();
        assert_eq!(node["content"]["body"][0]["type"], "outlet");
        assert_eq!(node["content"]["tabs"][0]["type"], "page-tabs");
    }

    #[test]
    fn on_event_merges_by_event_name() {
        let node = Node::new("button")
            .on("click", json!([{ "type": "refreshPage" }]))
            .on("mouseenter", json!([]))
            .build();
        assert!(node["onEvent"]["click"].is_array());
        assert!(node["onEvent"]["mouseenter"].is_array());
    }

    #[test]
    fn action_is_node_level_not_props() {
        let node = Node::new("button")
            .prop("text", "删除")
            .action(json!([{ "type": "close" }]))
            .build();
        assert!(node["action"].is_array());
        assert!(node["props"].get("action").is_none());
    }
}
