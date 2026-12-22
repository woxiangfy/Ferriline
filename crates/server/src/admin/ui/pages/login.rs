//! 登录页 Schema。
//!
//! 未登录时外壳（`ui/shell.html`）发现 `/api/auth/me` 401，就取 `/api/ui/login` 并用
//! 同一个 Budding 运行时渲染这份 Schema：页面结构同样只来自服务端，不在外壳里手写表单。
//! 登录成功后由 Schema 里的内置 `refreshPage {reload:true}` 整页重载，回到正常管理界面。

use serde_json::{Value, json};

use super::super::ctx::UiCtx;
use super::super::node::Node;

pub fn schema(ctx: &UiCtx) -> Value {
    Node::new("page")
        .body([Node::new("flex")
            .prop("align", "center")
            .prop("justify", "center")
            .prop("noMargin", true)
            .style(json!({ "minHeight": "100vh" }))
            .body([Node::new("card")
                .prop("title", "Ferriline")
                .prop("subtitle", "管理面登录")
                .style(json!({ "width": "360px", "maxWidth": "92vw" }))
                .body([Node::new("form")
                    .prop(
                        "api",
                        json!({ "method": "POST", "url": ctx.url("/api/auth/login") }),
                    )
                    // 不写静态 errorMessage：服务端 401 / 429 / 403 的 message 各不相同
                    // （口令错误 / 失败次数过多 / 尚未设置口令），交给请求适配器透出。
                    .prop("actionsAlign", "end")
                    .prop(
                        "onSuccess",
                        json!([{ "type": "refreshPage", "props": { "reload": true } }]),
                    )
                    .body([
                        Node::new("input-text")
                            .prop("name", "username")
                            .prop("label", "用户名")
                            .prop("required", true)
                            .prop("autocomplete", "username")
                            .test_id("login-user"),
                        Node::new("input-text")
                            .prop("name", "password")
                            .prop("label", "口令")
                            .prop("type", "password")
                            .prop("required", true)
                            .prop("autocomplete", "current-password")
                            .test_id("login-pass"),
                    ])
                    .content(
                        "actions",
                        [Node::new("button")
                            .prop("text", "登录")
                            .prop("color", "primary")
                            .prop("variant", "flat")
                            .action(json!({ "type": "submit" }))
                            .test_id("login-btn")],
                    )])
                .test_id("login-card")])
            .test_id("login-page")])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_schema_is_a_form_posting_to_login_endpoint() {
        let schema = schema(&UiCtx::new("/abc"));
        assert_eq!(schema["type"], "page");
        let form = &schema["body"][0]["body"][0]["body"][0];
        assert_eq!(form["type"], "form");
        assert_eq!(form["props"]["api"]["method"], "POST");
        assert_eq!(form["props"]["api"]["url"], "/abc/api/auth/login");
        assert_eq!(form["props"]["onSuccess"][0]["type"], "refreshPage");
        assert_eq!(form["props"]["onSuccess"][0]["props"]["reload"], true);

        let fields = form["body"].as_array().expect("表单字段是数组");
        let names: Vec<&str> = fields
            .iter()
            .map(|field| field["props"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["username", "password"]);
        assert_eq!(fields[1]["props"]["type"], "password");
        assert_eq!(fields[0]["testId"], "login-user");
        assert_eq!(fields[1]["testId"], "login-pass");

        let button = &form["content"]["actions"][0];
        assert_eq!(button["action"]["type"], "submit");
        assert_eq!(button["testId"], "login-btn");
    }
}
