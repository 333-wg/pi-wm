use chrono::Utc;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use uuid::Uuid;
use wuming_protocol::TerminalSessionInfo;

use crate::SandboxError;

const MAX_SCROLLBACK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct TerminalOutputChunk {
    pub terminal_id: String,
    pub seq: u64,
    pub data: String,
    pub exited: bool,
    pub exit_code: Option<i32>,
}

struct ActiveTerminal {
    info: TerminalSessionInfo,
    master: Box<dyn MasterPty + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    pid: Option<u32>,
    scrollback: Arc<Mutex<VecDeque<u8>>>,
    alive: Arc<Mutex<bool>>,
    tx: broadcast::Sender<TerminalOutputChunk>,
}

/// Decodes valid UTF-8 chunks while buffering up to 3 trailing incomplete UTF-8 bytes
/// across consecutive PTY reads so multi-byte Chinese characters never split into U+FFFD.
fn decode_utf8_stream_chunk(pending: &mut Vec<u8>, incoming: &[u8]) -> String {
    pending.extend_from_slice(incoming);
    let mut out = String::new();
    let mut offset = 0usize;
    while offset < pending.len() {
        match std::str::from_utf8(&pending[offset..]) {
            Ok(valid) => {
                out.push_str(valid);
                offset = pending.len();
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    if let Ok(valid) = std::str::from_utf8(&pending[offset..offset + valid_len]) {
                        out.push_str(valid);
                    }
                    offset += valid_len;
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        offset += bad_len;
                    }
                    None => {
                        // Incomplete multi-byte sequence at the tail: carry over to next read.
                        break;
                    }
                }
            }
        }
    }
    if offset > 0 {
        pending.drain(..offset);
    }
    out
}

#[derive(Clone, Default)]
pub struct TerminalManager {
    sessions: Arc<Mutex<HashMap<String, ActiveTerminal>>>,
}

impl TerminalManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn(
        &self,
        workspace_id: &str,
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalSessionInfo, SandboxError> {
        self.spawn_with_shell(workspace_id, cwd, cols, rows, None)
    }

    pub fn spawn_with_shell(
        &self,
        workspace_id: &str,
        cwd: &Path,
        cols: u16,
        rows: u16,
        shell_id: Option<&str>,
    ) -> Result<TerminalSessionInfo, SandboxError> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(4),
                cols: cols.max(20),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| SandboxError::InvalidArgs(format!("openpty failed: {e}")))?;

        let (shell_name, is_powershell, is_unix_login) = if cfg!(windows) {
            match shell_id.map(str::trim) {
                Some("cmd") | Some("cmd.exe") => ("cmd.exe".to_string(), false, false),
                _ => ("powershell.exe".to_string(), true, false),
            }
        } else if cfg!(target_os = "macos") {
            let resolved = match shell_id.map(str::trim) {
                Some("zsh") | Some("/bin/zsh") => "/bin/zsh".to_string(),
                Some("bash") | Some("/bin/bash") => "/bin/bash".to_string(),
                Some("sh") | Some("/bin/sh") => "/bin/sh".to_string(),
                _ => std::env::var("SHELL")
                    .ok()
                    .filter(|s| Path::new(s).is_file())
                    .unwrap_or_else(|| {
                        if Path::new("/bin/zsh").exists() {
                            "/bin/zsh".to_string()
                        } else {
                            "/bin/sh".to_string()
                        }
                    }),
            };
            let login = resolved.ends_with("zsh") || resolved.ends_with("bash");
            (resolved, false, login)
        } else {
            let resolved = match shell_id.map(str::trim) {
                Some("bash") => "bash".to_string(),
                Some("zsh") => "zsh".to_string(),
                _ => "sh".to_string(),
            };
            (resolved, false, false)
        };
        let mut cmd = CommandBuilder::new(&shell_name);
        if cfg!(windows) && is_powershell {
            cmd.arg("-NoLogo");
        } else if is_unix_login {
            cmd.arg("-l");
        }
        cmd.cwd(cwd);

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| SandboxError::InvalidArgs(format!("spawn shell failed: {e}")))?;
        let pid = child.process_id();
        let killer = child.clone_killer();
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| SandboxError::InvalidArgs(format!("pty reader failed: {e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| SandboxError::InvalidArgs(format!("pty writer failed: {e}")))?;

        let id = format!("term_{}", Uuid::new_v4().simple());
        let info = TerminalSessionInfo {
            id: id.clone(),
            workspace_id: workspace_id.to_string(),
            shell: shell_name.into(),
            cwd: cwd.to_string_lossy().to_string(),
            cols: cols.max(20),
            rows: rows.max(4),
            alive: true,
            created_at: Utc::now(),
        };

        let scrollback = Arc::new(Mutex::new(VecDeque::with_capacity(16 * 1024)));
        let alive = Arc::new(Mutex::new(true));
        let (tx, _) = broadcast::channel(1024);

        let sb_clone = scrollback.clone();
        let alive_clone = alive.clone();
        let tx_clone = tx.clone();
        let id_clone = id.clone();

        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut pending_utf8: Vec<u8> = Vec::with_capacity(8);
            let mut seq = 0u64;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        seq += 1;
                        let slice = &buf[..n];
                        {
                            let mut sb = sb_clone.lock().unwrap_or_else(|e| e.into_inner());
                            sb.extend(slice);
                            while sb.len() > MAX_SCROLLBACK_BYTES {
                                sb.pop_front();
                            }
                        }
                        let text = decode_utf8_stream_chunk(&mut pending_utf8, slice);
                        if !text.is_empty() {
                            let _ = tx_clone.send(TerminalOutputChunk {
                                terminal_id: id_clone.clone(),
                                seq,
                                data: text,
                                exited: false,
                                exit_code: None,
                            });
                        }
                    }
                    Err(_) => break,
                }
            }
            if !pending_utf8.is_empty() {
                seq += 1;
                let tail = String::from_utf8_lossy(&pending_utf8).into_owned();
                let _ = tx_clone.send(TerminalOutputChunk {
                    terminal_id: id_clone.clone(),
                    seq,
                    data: tail,
                    exited: false,
                    exit_code: None,
                });
            }
            let exit_code = child.wait().ok().map(|status| status.exit_code() as i32);
            *alive_clone.lock().unwrap_or_else(|e| e.into_inner()) = false;
            seq += 1;
            let _ = tx_clone.send(TerminalOutputChunk {
                terminal_id: id_clone,
                seq,
                data: String::new(),
                exited: true,
                exit_code,
            });
        });

        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            id,
            ActiveTerminal {
                info: info.clone(),
                master: pair.master,
                writer: Arc::new(Mutex::new(writer)),
                killer,
                pid,
                scrollback,
                alive,
                tx,
            },
        );
        Ok(info)
    }

    pub fn list(&self, workspace_id: Option<&str>) -> Vec<TerminalSessionInfo> {
        let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|t| workspace_id.map_or(true, |w| t.info.workspace_id == w))
            .map(|t| {
                let mut info = t.info.clone();
                info.alive = *t.alive.lock().unwrap_or_else(|e| e.into_inner());
                info
            })
            .collect()
    }

    pub fn write_input(&self, id: &str, data: &str) -> Result<(), SandboxError> {
        let writer = {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.get(id)
                .map(|t| t.writer.clone())
                .ok_or_else(|| SandboxError::InvalidArgs(format!("terminal not found: {id}")))?
        };
        let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
        w.write_all(data.as_bytes())?;
        w.flush()?;
        Ok(())
    }

    pub fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<(), SandboxError> {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let term = map
            .get_mut(id)
            .ok_or_else(|| SandboxError::InvalidArgs(format!("terminal not found: {id}")))?;
        term.master
            .resize(PtySize {
                rows: rows.max(4),
                cols: cols.max(20),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| SandboxError::InvalidArgs(format!("resize failed: {e}")))?;
        term.info.cols = cols.max(20);
        term.info.rows = rows.max(4);
        Ok(())
    }

    pub fn read_scrollback(&self, id: &str) -> Result<String, SandboxError> {
        let sb_arc = {
            let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.get(id)
                .map(|t| t.scrollback.clone())
                .ok_or_else(|| SandboxError::InvalidArgs(format!("terminal not found: {id}")))?
        };
        let sb = sb_arc.lock().unwrap_or_else(|e| e.into_inner());
        let bytes: Vec<u8> = sb.iter().copied().collect();
        Ok(String::from_utf8_lossy(&bytes).to_string())
    }

    pub fn read_scrollback_clean(&self, id: &str) -> Result<String, SandboxError> {
        let raw = self.read_scrollback(id)?;
        Ok(strip_ansi_codes(&raw))
    }

    pub fn subscribe(&self, id: &str) -> Result<broadcast::Receiver<TerminalOutputChunk>, SandboxError> {
        let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let term = map
            .get(id)
            .ok_or_else(|| SandboxError::InvalidArgs(format!("terminal not found: {id}")))?;
        Ok(term.tx.subscribe())
    }

    pub fn get_info(&self, id: &str) -> Option<TerminalSessionInfo> {
        let map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.get(id).map(|t| {
            let mut info = t.info.clone();
            info.alive = *t.alive.lock().unwrap_or_else(|e| e.into_inner());
            info
        })
    }

    pub fn close(&self, id: &str) -> bool {
        let removed = {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(id)
        };
        if let Some(mut term) = removed {
            let _ = term.killer.kill();
            crate::kill_process_tree(term.pid);
            true
        } else {
            false
        }
    }

    pub fn close_all(&self) {
        let terms: Vec<ActiveTerminal> = {
            let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, v)| v).collect()
        };
        for mut term in terms {
            let _ = term.killer.kill();
            crate::kill_process_tree(term.pid);
        }
    }
}

/// Strip ANSI CSI/OSC escape sequences so ConPTY/PTY output renders cleanly in plain text views.
pub fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI sequence ends with byte in 0x40..=0x7E
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC sequence ends with BEL (\x07) or ST (\x1b\\)
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if ch == '\r' {
            // Normalize CRLF cleanly
            if chars.peek() != Some(&'\n') {
                // Skip standalone carriage returns used for progress redraws
            }
        } else if !ch.is_control() || ch == '\n' || ch == '\t' {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::decode_utf8_stream_chunk;

    #[test]
    fn utf8_stream_decoder_preserves_split_chinese_characters() {
        let sample = "中文终端输出测试：已完成编译 🎉\r\n";
        let bytes = sample.as_bytes();
        let mut pending = Vec::new();
        let mut decoded = String::new();
        for b in bytes {
            decoded.push_str(&decode_utf8_stream_chunk(&mut pending, &[*b]));
        }
        assert!(pending.is_empty());
        assert_eq!(decoded, sample);
        assert!(!decoded.contains('\u{FFFD}'));
    }
}
