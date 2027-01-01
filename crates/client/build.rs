// 双端副本：crates/server/build.rs 与 crates/client/build.rs 必须逐字一致（由 frl-service 单测校验）。
// 改注入逻辑必须两处同改；出现第三个使用方或注入逻辑需实质扩展时，再抽 build-dependency crate。
//! 把 git 短 commit 编进 `--version`：发布现场能直接对上「这个二进制来自哪次提交」。
//!
//! 优先读构建环境变量 `FRL_GIT_COMMIT`（源码包 / 容器构建可显式传入），否则在源码目录
//! 里问 git；两者都拿不到（如 Docker 构建上下文不含 `.git`）时为 `unknown`。

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("Cargo 必设该变量"));
    let commit = std::env::var("FRL_GIT_COMMIT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| git(&manifest, &["rev-parse", "--short=12", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_string());

    // 普通提交更新的是分支 ref，HEAD 内容不变；把解析出的 ref 文件也登记为输入
    if let Some(git_dir) = git(&manifest, &["rev-parse", "--absolute-git-dir"]).map(PathBuf::from) {
        let mut inputs = vec![git_dir.join("HEAD"), git_dir.join("packed-refs")];
        if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD"))
            && let Some(reference) = head.trim().strip_prefix("ref:")
        {
            inputs.push(git_dir.join(reference.trim()));
        }
        for path in inputs {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    println!("cargo:rerun-if-env-changed=FRL_GIT_COMMIT");
    println!("cargo:rustc-env=FRL_GIT_COMMIT={commit}");
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}
