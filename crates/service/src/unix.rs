//! Linux systemd 适配层：写 unit 文件 + 调 systemctl。
//!
//! 与 Windows 侧的差别：systemd 自己负责「进程守护 + 停止信号」，二进制不需要任何
//! 服务入口，因此这里只有管理动作（[`ServiceContext`] 是给二进制签名占位的空实现）。

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, bail};

use crate::spec::{Action, ServiceSpec, StartType};

/// 系统级 unit 目录；测试与自定义前缀只看 [`unit_path`]
const SYSTEM_UNIT_DIR: &str = "/etc/systemd/system";

/// systemd 路径下不需要服务入口：所有方法都是空转，仅用于统一两个二进制的签名
pub struct ServiceContext;

impl ServiceContext {
    pub fn report_progress(&self, _checkpoint: u32) -> Result<()> {
        Ok(())
    }

    pub fn report_ready(&self) -> Result<()> {
        Ok(())
    }

    /// systemd 用 SIGTERM 停止进程，不会走到这里
    pub async fn wait_shutdown(&self) {
        std::future::pending::<()>().await
    }
}

pub(crate) fn run(action: Action, spec: &ServiceSpec) -> Result<()> {
    match action {
        Action::Install { args, start_type } => install(spec, &args, start_type),
        Action::Uninstall => uninstall(spec),
        Action::Start => systemctl(&["start", spec.name], "启动"),
        Action::Stop => systemctl(&["stop", spec.name], "停止"),
        Action::Restart => systemctl(&["restart", spec.name], "重启"),
        Action::Status => status(spec),
    }
}

/// unit 文件路径
fn unit_path(name: &str) -> PathBuf {
    Path::new(SYSTEM_UNIT_DIR).join(format!("{name}.service"))
}

fn install(spec: &ServiceSpec, args: &[String], start_type: Option<StartType>) -> Result<()> {
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    // systemd 不解析相对路径：exe 与工作目录都必须绝对
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let workdir = exe.parent().context("无法获取可执行文件所在目录")?;

    let path = unit_path(spec.name);
    // 首次安装默认 auto（与 Windows 侧一致）；unit 已存在且未指定 --start-type 时
    // 保持当前的 enable 状态，避免「只改一次配置」把手动服务悄悄改成开机自启
    let existed = path.exists();
    let effective = match (start_type, existed) {
        (Some(start_type), _) => Some(start_type),
        (None, false) => Some(StartType::Auto),
        (None, true) => None,
    };

    let content = unit_contents(spec, &exe, workdir, args);
    std::fs::write(&path, content).with_context(|| {
        format!(
            "写入 unit 文件失败: {}（系统级服务需要 root，请用 sudo 执行）",
            path.display()
        )
    })?;
    // systemd 对 unit 文件权限的要求：0644（umask 会影响 fs::write 的结果，显式设置）
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("设置 unit 文件权限失败: {}", path.display()))?;

    systemctl(&["daemon-reload"], "重新加载 unit")?;
    match effective {
        // 没指定就不碰 enable 状态：重复 install 只改配置时，不该顺带改开机自启
        None => {}
        // 只有 auto 才落「开机自启」；manual / disabled 都取消 enable
        Some(StartType::Auto) => systemctl(&["enable", spec.name], "设置开机自启")?,
        Some(StartType::Manual) | Some(StartType::Disabled) => {
            let _ = systemctl_quiet(&["disable", spec.name]);
        }
    }

    println!("服务已安装: {}", path.display());
    match effective {
        Some(start_type) => println!("启动类型: {}", start_type.label()),
        None => println!("启动类型: 保持原状（未指定 --start-type）"),
    }
    println!("启动: systemctl start {}", spec.name);
    println!("状态: systemctl status {}", spec.name);
    Ok(())
}

fn uninstall(spec: &ServiceSpec) -> Result<()> {
    let path = unit_path(spec.name);
    // 先停再禁用：顺序反了 systemd 会拒绝（disabled 状态下 stop 是空操作，无害）
    let _ = systemctl_quiet(&["stop", spec.name]);
    let _ = systemctl_quiet(&["disable", spec.name]);

    if path.exists() {
        std::fs::remove_file(&path).with_context(|| {
            format!(
                "删除 unit 文件失败: {}（系统级服务需要 root，请用 sudo 执行）",
                path.display()
            )
        })?;
    } else {
        println!("unit 文件不存在: {}", path.display());
    }
    let _ = systemctl_quiet(&["daemon-reload"]);
    println!("服务已卸载: {}", spec.name);
    Ok(())
}

fn status(spec: &ServiceSpec) -> Result<()> {
    let path = unit_path(spec.name);
    if !path.exists() {
        println!("服务状态: 未安装（{}）", path.display());
        return Ok(());
    }
    println!("服务名称: {}", spec.name);
    println!("显示名称: {}", spec.display_name);
    println!("单元文件: {}", path.display());
    println!(
        "运行状态: {}",
        systemctl_capture(&["is-active", spec.name])?
    );
    println!(
        "启动类型: {}",
        enabled_label(&systemctl_capture(&["is-enabled", spec.name])?)
    );
    Ok(())
}

/// `is-enabled` 的输出转成与 Windows 侧一致的中文标签
fn enabled_label(value: &str) -> String {
    match value {
        "enabled" | "enabled-runtime" | "static" => StartType::Auto.label().to_string(),
        "disabled" | "masked" | "masked-runtime" => StartType::Disabled.label().to_string(),
        other => other.to_string(),
    }
}

/// 生成 unit 文件内容（纯函数，便于单测）
fn unit_contents(spec: &ServiceSpec, exe: &Path, workdir: &Path, args: &[String]) -> String {
    let mut command = quote_arg(&exe.to_string_lossy());
    for arg in args {
        command.push(' ');
        command.push_str(&quote_arg(arg));
    }
    format!(
        "[Unit]\n\
         Description={description}\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         WorkingDirectory={workdir}\n\
         ExecStart={command}\n\
         Restart=always\n\
         RestartSec=2\n\
         KillSignal=SIGTERM\n\
         TimeoutStopSec=15\n\
         LimitNOFILE=65535\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        // Description 是自由文本，但 '%' 仍会被当 specifier 前缀展开
        description = spec.description.replace('%', "%%"),
        workdir = quote_arg(&workdir.to_string_lossy()),
        command = command,
    )
}

/// 按 systemd 的规则给单个参数加引号
///
/// 两件事必须做，否则 unit 会被 systemd 解析成别的东西：
/// - `%` 是 specifier 前缀、`$` 会触发环境变量展开，都要先转义成 `%%` / `$$`；
/// - 含空白或引号的参数整体加双引号，内部 `"` 与 `\` 用反斜杠转义。
fn quote_arg(arg: &str) -> String {
    let escaped = arg.replace('%', "%%").replace('$', "$$");
    let needs_quote = escaped.is_empty()
        || escaped
            .chars()
            .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\'' || ch == '\\');
    if !needs_quote {
        return escaped;
    }
    let mut out = String::with_capacity(escaped.len() + 2);
    out.push('"');
    for ch in escaped.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

fn systemctl(args: &[&str], action: &str) -> Result<()> {
    let output = Command::new("systemctl")
        .args(args)
        .output()
        .with_context(|| {
            format!(
                "执行 systemctl {} 失败（系统没有 systemd？）",
                args.join(" ")
            )
        })?;
    if !output.status.success() {
        bail!(
            "systemctl {}（{action}）失败: {}",
            args.join(" "),
            output_text(&output)
        );
    }
    Ok(())
}

/// 只关心是否成功的 systemctl 调用（停止/禁用这类「本来就可能没在跑」的动作）
fn systemctl_quiet(args: &[&str]) -> bool {
    Command::new("systemctl")
        .args(args)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// 取 systemctl 的输出（is-active / is-enabled 用非零退出码表达状态，不能当错误）
fn systemctl_capture(args: &[&str]) -> Result<String> {
    let output = Command::new("systemctl")
        .args(args)
        .output()
        .with_context(|| {
            format!(
                "执行 systemctl {} 失败（系统没有 systemd？）",
                args.join(" ")
            )
        })?;
    Ok(output_text(&output))
}

fn output_text(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !stdout.is_empty() {
        return stdout;
    }
    String::from_utf8_lossy(&output.stderr).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: ServiceSpec = ServiceSpec {
        name: "frl",
        display_name: "ferriline 服务端",
        description: "ferriline 反向代理 / 端口映射服务端",
    };

    fn spec_args() -> Vec<String> {
        vec![
            "--config".to_string(),
            "/etc/frl/frl.toml".to_string(),
            "server".to_string(),
        ]
    }

    #[test]
    fn unit_contents_is_a_valid_systemd_unit() {
        let text = unit_contents(
            &SPEC,
            Path::new("/usr/local/bin/frl"),
            Path::new("/usr/local/bin"),
            &spec_args(),
        );
        assert!(text.contains("Description=ferriline 反向代理 / 端口映射服务端"));
        assert!(text.contains("WorkingDirectory=/usr/local/bin"));
        assert!(text.contains("ExecStart=/usr/local/bin/frl --config /etc/frl/frl.toml server"));
        assert!(text.contains("Restart=always"));
        // 停止必须走 SIGTERM：服务端靠它触发 GoAway + 会话收尾
        assert!(text.contains("KillSignal=SIGTERM"));
        assert!(text.contains("WantedBy=multi-user.target"));
        // 不允许出现 --run-as-service：那是 Windows SCM 专用入口
        assert!(!text.contains("--run-as-service"));
    }

    #[test]
    fn args_with_spaces_are_quoted() {
        let args = vec![
            "--config".to_string(),
            "/opt/my frl/frl.toml".to_string(),
            "server".to_string(),
        ];
        let text = unit_contents(
            &SPEC,
            Path::new("/opt/my frl/frl"),
            Path::new("/opt/my frl"),
            &args,
        );
        assert!(
            text.contains(r#"ExecStart="/opt/my frl/frl" --config "/opt/my frl/frl.toml" server"#)
        );
        assert!(text.contains(r#"WorkingDirectory="/opt/my frl""#));
    }

    #[test]
    fn percent_and_dollar_are_escaped() {
        // % 是 systemd 的 specifier 前缀，$ 会触发变量展开：必须转义成字面量
        assert_eq!(quote_arg("/data/100%"), "/data/100%%");
        assert_eq!(quote_arg("a$b"), "a$$b");
        assert_eq!(quote_arg("/data/100%/x y"), r#""/data/100%%/x y""#);
        // 引号与反斜杠在带引号的参数里要再转义一层
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(r"a\b"), r#""a\\b""#);
        assert_eq!(quote_arg(""), r#""""#);
    }

    #[test]
    fn enabled_label_maps_to_the_same_vocabulary_as_windows() {
        assert_eq!(enabled_label("enabled"), "自动");
        assert_eq!(enabled_label("static"), "自动");
        assert_eq!(enabled_label("disabled"), "已禁用");
        assert_eq!(enabled_label("masked"), "已禁用");
        assert_eq!(enabled_label("weird"), "weird");
    }

    #[test]
    fn unit_path_is_under_etc_systemd_system() {
        assert_eq!(
            unit_path("frl-client"),
            PathBuf::from("/etc/systemd/system/frl-client.service")
        );
    }
}
