//! native 引擎适配层：holder 进程的 daemon 侧视图。
//! 状态的权威在 holder 写的状态文件（runtime/sessions/<name>.json），
//! daemon 通过读文件 + 探活 holder 实现 info/list/reconcile。

use super::{Engine, EngineKind, EngineSessionInfo};
use crate::protocol::SessionSpec;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// holder 维护的会话实况（状态文件 schema）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HolderStatus {
    pub name: String,
    /// 真实命令 pid
    pub pid: i32,
    /// 子进程组（= 子进程 pid，daemon 据此整组杀灭）
    pub pgid: i32,
    pub holder_pid: i32,
    pub started_at_ms: u64,
    /// running | exited
    pub status: String,
    pub clients: u32,
    pub exit_code: Option<i32>,
    /// holder 实际 bind 的会话 socket 全路径（A12：socket 路径的唯一权威）。
    /// daemon 的 attach_args/kill_session 从这里读，不自行推导——daemon 与 holder
    /// 版本错位时路径算法可能不同（v0.3.2 的失联事故）。旧文件缺此字段 → 计算式回退。
    #[serde(default)]
    pub sock: String,
}

pub fn sessions_runtime_dir() -> Result<PathBuf, String> {
    crate::paths::runtime_dir()
        .map(|d| d.join("sessions"))
        .map_err(|e| e.to_string())
}

/// 会话 socket 文件名：名字的 sha256 前 12 hex，`s-<hash>.sock`。
/// 不用会话全名——长项目名（如 pioneeringpark-official-frontend）的会话名
/// 会把 socket 路径顶过 macOS SUN_LEN 上限（~104），bind 失败 → holder_timeout。
/// 状态文件仍用全名（普通文件无此限制），socket 与状态文件名解耦。
pub fn session_sock_file(name: &str) -> String {
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(name.as_bytes())
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("s-{hex}.sock")
}

pub fn session_status_path(name: &str) -> Result<PathBuf, String> {
    Ok(sessions_runtime_dir()?.join(format!("{name}.json")))
}

/// 计算式 socket 路径：holder bind 时的缺省路径（holder 与 daemon 同二进制时二者一致）。
pub fn session_sock_path(name: &str) -> Result<PathBuf, String> {
    Ok(sessions_runtime_dir()?.join(session_sock_file(name)))
}

/// socket 路径的权威读取（A12）：holder bind 后把实际路径写进状态文件（HolderStatus.sock），
/// daemon 侧一律从这里读。状态文件缺失 / 旧格式（无 sock 字段）→ 退回计算式路径。
pub fn session_sock_path_from_status(name: &str) -> Result<PathBuf, String> {
    let text = session_status_path(name)
        .and_then(|p| std::fs::read_to_string(p).map_err(|e| e.to_string()))
        .ok();
    sock_path_from_status_text(text.as_deref(), name)
}

/// 纯函数便于测试：从状态文件文本解析权威 socket 路径，无法解析时回退计算式。
fn sock_path_from_status_text(text: Option<&str>, name: &str) -> Result<PathBuf, String> {
    let fallback = session_sock_path(name)?;
    let recorded = text
        .and_then(|t| serde_json::from_str::<HolderStatus>(t).ok())
        .map(|st| st.sock)
        .filter(|s| !s.is_empty());
    Ok(recorded.map(PathBuf::from).unwrap_or(fallback))
}

pub struct PtyEngine;

impl Engine for PtyEngine {
    fn create(&self, spec: &SessionSpec, _exe: &Path) -> Result<(), String> {
        // socket 路径护栏（macOS SUN_LEN=104）：给出可行动的报错而非 holder_timeout
        let sock = session_sock_path(&spec.name)?;
        if sock.to_string_lossy().len() > 100 {
            return Err(format!(
                "{}: {}",
                t!("err.sock_too_long", path = sock.display()),
                t!("err.shorten_xdg_runtime_dir")
            ));
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let daemon_log = crate::paths::daemon_log().map_err(|e| e.to_string())?;
        if let Some(p) = daemon_log.parent() {
            let _ = crate::paths::ensure_dir(p);
        }
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&daemon_log)
            .map_err(|e| e.to_string())?;
        let log2 = log.try_clone().map_err(|e| e.to_string())?;
        // holder 自己 setsid；不用 process_group（否则 setsid 失败）
        Command::new(exe)
            .args(["_holder", "--spec"])
            .arg(&spec.spec_path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(log2))
            .stderr(std::process::Stdio::from(log))
            .spawn()
            .map_err(|e| t!("err.incubate_holder", e = e).to_string())?;
        // 等 holder 就绪（状态文件出现）；旧残留文件已由 kill_session 清掉，再兜底一次
        let status_path = session_status_path(&spec.name)?;
        let _ = std::fs::remove_file(&status_path);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if status_path.is_file() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        self.kill_session(&spec.name).ok();
        Err(t!("err.holder_timeout").to_string())
    }

    fn start_obs(&self, _spec: &SessionSpec, _exe: &Path) -> Result<(), String> {
        Ok(()) // holder 全自带：日志、退出码、元数据都在状态文件里
    }

    fn info(&self, name: &str) -> Result<Option<EngineSessionInfo>, String> {
        let Ok(p) = session_status_path(name) else {
            return Ok(None);
        };
        let Ok(text) = std::fs::read_to_string(p) else {
            return Ok(None);
        };
        let Ok(st) = serde_json::from_str::<HolderStatus>(&text) else {
            return Ok(None);
        };
        let alive = holder_alive(&st);
        if st.status == "running" && !alive {
            return Ok(None); // holder 崩溃 → 会话已死（janitor 记 session-gone）
        }
        Ok(Some(EngineSessionInfo {
            name: st.name,
            attached: st.clients as usize,
            pane_pid: st.pid,
            pane_dead: st.status == "exited",
            pane_dead_status: st.exit_code,
        }))
    }

    fn list(&self) -> Result<Vec<EngineSessionInfo>, String> {
        let dir = sessions_runtime_dir()?;
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let Some(name) = e
                    .path()
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                else {
                    continue;
                };
                if let Some(Some(info)) = self
                    .info(&name)
                    .ok()
                    .filter(|i| i.as_ref().map(|x| !x.pane_dead).unwrap_or(false))
                {
                    out.push(info);
                }
            }
        }
        Ok(out)
    }

    fn kill_session(&self, name: &str) -> Result<(), String> {
        let status = session_status_path(name).map_err(|e| e.to_string())?;
        // socket 路径以 holder 状态文件的记录为权威（A12）；
        // 计算式路径一并清理，覆盖版本错位过渡期的双路径残留
        let sock = session_sock_path_from_status(name).map_err(|e| e.to_string())?;
        let computed = session_sock_path(name).ok();
        let text = std::fs::read_to_string(&status).ok();
        let st: Option<HolderStatus> = text.and_then(|t| serde_json::from_str(&t).ok());
        if let Some(st) = &st {
            if st.status == "running" && holder_alive(st) {
                // 授权路径：Kill 帧 → holder 杀子进程组并走正常收尸
                let sent = std::os::unix::net::UnixStream::connect(&sock)
                    .and_then(|mut s| {
                        use std::io::Write;
                        let f = super::super::holder::frame(super::super::holder::F_KILL, &[]);
                        s.write_all(&f)
                    })
                    .is_ok();
                if sent {
                    // 同步等待 holder 退场（状态文件由 holder 保留、socket 先删），
                    // 否则 create 的"状态文件出现"等待会被旧文件立即满足 → 新旧 holder 混跑
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                    while std::time::Instant::now() < deadline {
                        if !sock.exists() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
                if sock.exists() {
                    let _ = unsafe { libc::kill(st.holder_pid, libc::SIGKILL) };
                    let _ = unsafe { libc::kill(-st.pgid, libc::SIGKILL) };
                }
            }
        }
        // 已退出 / holder 已死 / 超时兜底：清残留文件（记录式 + 计算式双路径兜底）
        let _ = std::fs::remove_file(&status);
        let _ = std::fs::remove_file(&sock);
        if let Some(c) = computed {
            if c != sock {
                let _ = std::fs::remove_file(c);
            }
        }
        Ok(())
    }

    fn kill_group(&self, pgid: i32, sig: i32) -> Result<(), String> {
        let r = unsafe { libc::kill(-pgid, sig) };
        if r == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(t!("err.kill_group", pgid = pgid, sig = sig, err = err).to_string())
        }
    }

    fn set_status(&self, _name: &str, _status: &str) -> Result<(), String> {
        Ok(()) // 状态文件由 holder 维护
    }

    fn meta(&self, _name: &str, _key: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn pipe(&self, _name: &str, _log: &Path, _on: bool) -> Result<(), String> {
        Ok(()) // holder 自管日志
    }

    fn attach_args(&self, name: &str, readonly: bool) -> Vec<String> {
        let mut v = vec![std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| "kp".into())];
        v.push("_attach".into());
        // 路径以 holder 状态文件记录为权威（A12）：daemon 版本落后/超前时
        // 也不会把客户端指到旧算法算出的失效路径上
        if let Ok(sock) = session_sock_path_from_status(name) {
            v.push("--socket".into());
            v.push(sock.to_string_lossy().to_string());
        }
        if readonly {
            v.push("--readonly".into());
        }
        v
    }
}

impl EngineKind {
    pub fn parse(s: &str) -> Option<EngineKind> {
        match s {
            "native" => Some(EngineKind::Native),
            "tmux" => Some(EngineKind::Tmux),
            _ => None,
        }
    }
}

fn holder_alive(st: &HolderStatus) -> bool {
    unsafe { libc::kill(st.holder_pid, 0) == 0 }
}

#[cfg(test)]
mod sock_tests {
    use super::*;

    #[test]
    fn sock_file_is_short_stable_and_name_dependent() {
        let a = session_sock_file("kp-pioneeringpark-official-frontend-abcdef1234567890");
        let b = session_sock_file("kp-pioneeringpark-official-frontend-abcdef1234567890");
        let c = session_sock_file("kp-short-x-abcdef1234567890");
        assert_eq!(a, b, "同名必须同路径");
        assert_ne!(a, c, "异名必须异路径");
        assert!(a.len() <= 20, "socket 文件名应短（{}）", a.len());
        assert!(a.starts_with("s-") && a.ends_with(".sock"));
    }

    #[test]
    fn long_project_socket_path_stays_under_limit() {
        // 复现用户场景：长项目名的会话，socket 全路径必须低于 macOS SUN_LEN 上限
        let name = "kp-pioneeringpark-official-frontend-abcdef1234567890";
        let dir = sessions_runtime_dir().unwrap();
        let path = dir.join(session_sock_file(name));
        assert!(
            path.to_string_lossy().len() < 100,
            "socket 路径过长: {}",
            path.display()
        );
    }

    #[test]
    fn sock_path_prefers_status_recorded_over_computed() {
        // A12：权威在 holder。状态文件记录了实际 bind 路径 → 读记录，不自行计算
        // （daemon 与 holder 版本错位时二者算法可能不同——v0.3.2 失联事故的根治点）
        let recorded = "/tmp/kp-test-other/s-abcdef123456.sock";
        let text = format!(
            r#"{{"name":"x","pid":1,"pgid":1,"holder_pid":1,"started_at_ms":0,"status":"running","clients":0,"exit_code":null,"sock":"{recorded}"}}"#
        );
        assert_eq!(
            sock_path_from_status_text(Some(&text), "x").unwrap(),
            PathBuf::from(recorded)
        );
        // 旧格式（无 sock 字段）→ 计算式回退
        let legacy = r#"{"name":"x","pid":1,"pgid":1,"holder_pid":1,"started_at_ms":0,"status":"running","clients":0,"exit_code":null}"#;
        assert_eq!(
            sock_path_from_status_text(Some(legacy), "x").unwrap(),
            session_sock_path("x").unwrap()
        );
        // 状态文件缺失 / 坏 JSON → 计算式回退
        assert_eq!(
            sock_path_from_status_text(None, "x").unwrap(),
            session_sock_path("x").unwrap()
        );
        assert_eq!(
            sock_path_from_status_text(Some("not json"), "x").unwrap(),
            session_sock_path("x").unwrap()
        );
    }
}
