//! Privacy, fail-closed Private mode, password-manager blackout, disclosure consent, and HMAC owner proof.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::protocol::DisplayInfo;

/// Process identity binding (PID + OS process creation timestamp) so PID reuse cannot hijack Private mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetBinding {
    pub pid: u32,
    pub start_time: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum CaptureScope {
    FullScreen {
        display: u32,
    },
    Private {
        display: u32,
        binding: TargetBinding,
        name: String,
    },
}

impl CaptureScope {
    pub fn binding(&self) -> Option<TargetBinding> {
        match self {
            CaptureScope::Private { binding, .. } => Some(*binding),
            CaptureScope::FullScreen { .. } => None,
        }
    }

    pub fn display(&self) -> u32 {
        match self {
            CaptureScope::FullScreen { display } | CaptureScope::Private { display, .. } => *display,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub owner: TargetBinding,
    pub exe_name: String,
    pub title: String,
    pub rect: [f64; 4],
    pub on_screen: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CapturePlan {
    pub region: [f64; 4],
    pub keep: Option<Vec<[f64; 4]>>,
    pub windows: Option<u32>,
    pub hide: Vec<[f64; 4]>,
    pub hide_password_managers: bool,
}

/// Known password manager desktop applications and system credential dialogs.
pub const PASSWORD_MANAGER_APPS: &[&str] = &[
    "1password",
    "bitwarden",
    "keepassxc",
    "keepass",
    "dashlane",
    "lastpass",
    "protonpass",
    "enpass",
    "nordpass",
    "roboform",
    "keychainaccess",
    "passwords",
    "credentialuibroker",
    "consent",
    "securityagent",
    "localauthenticationuiagent",
    "seahorse",
    "gcrprompter",
    "kwalletmanager",
];

pub const PASSWORD_MANAGER_TITLES: &[(&str, &str)] = &[
    ("explorer", "credentialmanager"),
    ("seahorse", "passwordsandkeys"),
    ("kwalletd", "kdewallet"),
];

fn squash(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Returns true if a window belongs to a password manager or system credential prompt.
pub fn is_password_manager(exe: &str, title: &str) -> bool {
    let file = exe.rsplit(['/', '\\']).next().unwrap_or(exe);
    let stem = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .or_else(|| file.strip_suffix(".app"))
        .unwrap_or(file);
    let app = squash(stem);
    if !app.is_empty() && PASSWORD_MANAGER_APPS.iter().any(|m| app.starts_with(m)) {
        return true;
    }
    let clean_title = squash(title);
    PASSWORD_MANAGER_TITLES
        .iter()
        .any(|(owner, t)| app.starts_with(owner) && clean_title == *t)
}

pub fn intersect(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let x1 = a[0].max(b[0]);
    let y1 = a[1].max(b[1]);
    let x2 = (a[0] + a[2]).min(b[0] + b[2]);
    let y2 = (a[1] + a[3]).min(b[1] + b[3]);
    (x2 > x1 && y2 > y1).then_some([x1, y1, x2 - x1, y2 - y1])
}

/// Subtract occluding rectangles above a password manager window so only visible parts are blacked out.
pub fn visible_parts(rect: [f64; 4], above: &[[f64; 4]]) -> Vec<[f64; 4]> {
    let mut parts = vec![rect];
    for hole in above {
        let mut next = Vec::with_capacity(parts.len() + 3);
        for p in parts {
            let Some([hx, hy, hw, hh]) = intersect(p, *hole) else {
                next.push(p);
                continue;
            };
            let [x, y, w, h] = p;
            if hy > y {
                next.push([x, y, w, hy - y]);
            }
            if hy + hh < y + h {
                next.push([x, hy + hh, w, y + h - (hy + hh)]);
            }
            if hx > x {
                next.push([x, hy, hx - x, hh]);
            }
            if hx + hw < x + w {
                next.push([hx + hw, hy, x + w - (hx + hw), hh]);
            }
        }
        parts = next;
    }
    parts
}

/// Compute visible password manager rectangles from front-to-back window list.
pub fn visible_vault_rects(front_to_back: &[WindowInfo]) -> Vec<[f64; 4]> {
    let mut out = Vec::new();
    let mut above: Vec<[f64; 4]> = Vec::new();
    for w in front_to_back {
        if !w.on_screen || w.rect[2] <= 0.0 || w.rect[3] <= 0.0 {
            continue;
        }
        if is_password_manager(&w.exe_name, &w.title) {
            out.extend(visible_parts(w.rect, &above));
        }
        above.push(w.rect);
    }
    out
}

/// Black out hidden rectangles (global coordinates) inside an RGB/RGBA pixel buffer before encoding.
pub fn black_out(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    channels: usize,
    region: [f64; 4],
    hide: &[[f64; 4]],
) {
    if region[2] <= 0.0 || region[3] <= 0.0 || width == 0 || height == 0 || channels == 0 {
        return;
    }
    let sx = width as f64 / region[2];
    let sy = height as f64 / region[3];
    for r in hide {
        let Some([x, y, w, h]) = intersect(*r, region) else {
            continue;
        };
        let x0 = (((x - region[0]) * sx).floor().max(0.0) as usize).min(width as usize);
        let y0 = (((y - region[1]) * sy).floor().max(0.0) as usize).min(height as usize);
        let x1 = (((x + w - region[0]) * sx).ceil().max(0.0) as usize).min(width as usize);
        let y1 = (((y + h - region[1]) * sy).ceil().max(0.0) as usize).min(height as usize);
        for row in y0..y1 {
            let start = (row * width as usize + x0) * channels;
            let end = (row * width as usize + x1) * channels;
            if let Some(line) = pixels.get_mut(start..end) {
                line.fill(0);
            }
        }
    }
}

/// Mask out everything OUTSIDE `keep` rectangles (for Private mode single-app capture).
pub fn mask_outside(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    channels: usize,
    region: [f64; 4],
    keep: &[[f64; 4]],
) {
    if region[2] <= 0.0 || region[3] <= 0.0 || width == 0 || height == 0 || channels == 0 {
        return;
    }
    let sx = width as f64 / region[2];
    let sy = height as f64 / region[3];
    let px_rects: Vec<(usize, usize, usize, usize)> = keep
        .iter()
        .filter_map(|r| intersect(*r, region))
        .map(|[x, y, w, h]| {
            let x0 = (((x - region[0]) * sx).floor().max(0.0) as usize).min(width as usize);
            let y0 = (((y - region[1]) * sy).floor().max(0.0) as usize).min(height as usize);
            let x1 = (((x + w - region[0]) * sx).ceil().max(0.0) as usize).min(width as usize);
            let y1 = (((y + h - region[1]) * sy).ceil().max(0.0) as usize).min(height as usize);
            (x0, y0, x1, y1)
        })
        .collect();

    let w_usize = width as usize;
    for row in 0..height as usize {
        for col in 0..w_usize {
            let inside = px_rects
                .iter()
                .any(|&(x0, y0, x1, y1)| col >= x0 && col < x1 && row >= y0 && row < y1);
            if !inside {
                let idx = (row * w_usize + col) * channels;
                if let Some(px) = pixels.get_mut(idx..idx + channels) {
                    px.fill(0);
                }
            }
        }
    }
}

/// Plan what a single capture frame is allowed to show (fail-closed in Private mode).
pub fn plan_capture(
    scope: &CaptureScope,
    display: &DisplayInfo,
    windows: &[WindowInfo],
    hide_password_managers: bool,
) -> Result<CapturePlan, String> {
    let display_bounds = [
        display.origin[0],
        display.origin[1],
        display.width_pt,
        display.height_pt,
    ];
    let hide = if hide_password_managers {
        visible_vault_rects(windows)
            .into_iter()
            .filter_map(|r| intersect(r, display_bounds))
            .collect()
    } else {
        Vec::new()
    };

    match scope {
        CaptureScope::FullScreen { .. } => Ok(CapturePlan {
            region: display_bounds,
            keep: None,
            windows: None,
            hide,
            hide_password_managers,
        }),
        CaptureScope::Private { binding, name, .. } => {
            let mine: Vec<[f64; 4]> = windows
                .iter()
                .filter(|w| w.owner == *binding && w.on_screen && w.rect[2] > 0.0 && w.rect[3] > 0.0)
                .filter_map(|w| intersect(w.rect, display_bounds))
                .collect();
            if mine.is_empty() {
                return Err(format!(
                    "Private mode: target app '{name}' has no visible window on screen (fail-closed)"
                ));
            }
            let mut x1 = f64::MAX;
            let mut y1 = f64::MAX;
            let mut x2 = f64::MIN;
            let mut y2 = f64::MIN;
            for r in &mine {
                x1 = x1.min(r[0]);
                y1 = y1.min(r[1]);
                x2 = x2.max(r[0] + r[2]);
                y2 = y2.max(r[1] + r[3]);
            }
            let pad = 8.0;
            let region = intersect(
                [x1 - pad, y1 - pad, (x2 - x1) + 2.0 * pad, (y2 - y1) + 2.0 * pad],
                display_bounds,
            )
            .unwrap_or(display_bounds);
            Ok(CapturePlan {
                region,
                keep: Some(mine.clone()),
                windows: Some(mine.len() as u32),
                hide,
                hide_password_managers,
            })
        }
    }
}

/// Persistent per-recipient user consent record (`pi-dive-consent.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConsentStore {
    pub accepted_services: BTreeSet<String>,
    pub accepted_at: Option<i64>,
}

impl ConsentStore {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create consent dir: {e}"))?;
        }
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, body).map_err(|e| format!("write consent: {e}"))
    }

    pub fn has_accepted(&self, recipient: &str) -> bool {
        self.accepted_services.contains(recipient)
    }

    pub fn accept(&mut self, recipients: &[String]) {
        for r in recipients {
            if !r.trim().is_empty() {
                self.accepted_services.insert(r.trim().to_string());
            }
        }
        self.accepted_at = Some(chrono::Utc::now().timestamp_millis());
    }
}

/// Standard RFC 2104 HMAC-SHA256 for brain <-> client owner proof handshake.
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut k = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        k[..32].copy_from_slice(&digest);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    hex::encode(outer.finalize())
}

pub fn owner_proof_client(token: &str, nonce: &str) -> String {
    hmac_sha256_hex(token.as_bytes(), format!("pi-dive owner app\n{nonce}").as_bytes())
}

pub fn owner_proof_brain(token: &str, nonce: &str) -> String {
    hmac_sha256_hex(token.as_bytes(), format!("pi-dive owner brain\n{nonce}").as_bytes())
}

/// Constant-time equality comparison for cryptographic tokens/proofs.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_and_blacks_out_password_managers() {
        assert!(is_password_manager("C:\\Program Files\\1Password\\1Password.exe", "1Password"));
        assert!(is_password_manager("Bitwarden.app", "Vault"));
        assert!(is_password_manager("CredentialUIBroker.exe", "Windows Security"));
        assert!(!is_password_manager("chrome.exe", "1Password - Wikipedia"));

        let mut pixels = vec![255u8; 10 * 10 * 3];
        black_out(&mut pixels, 10, 10, 3, [0.0, 0.0, 10.0, 10.0], &[[2.0, 2.0, 4.0, 4.0]]);
        // (3,3) is inside vault rect -> black
        let idx_in = (3 * 10 + 3) * 3;
        assert_eq!(&pixels[idx_in..idx_in + 3], &[0, 0, 0]);
        // (0,0) is outside -> untouched
        assert_eq!(&pixels[0..3], &[255, 255, 255]);
    }

    #[test]
    fn private_mode_fails_closed_when_window_missing() {
        let display = DisplayInfo {
            id: 1,
            width_pt: 1920.0,
            height_pt: 1080.0,
            scale: 1.0,
            origin: [0.0, 0.0],
        };
        let scope = CaptureScope::Private {
            display: 1,
            binding: TargetBinding { pid: 99, start_time: 1234 },
            name: "Notepad".into(),
        };
        assert!(plan_capture(&scope, &display, &[], true).is_err());
    }

    #[test]
    fn owner_proof_round_trip() {
        let p = owner_proof_client("secret-token", "nonce-1");
        assert!(ct_eq(&p, &owner_proof_client("secret-token", "nonce-1")));
        assert!(!ct_eq(&p, &owner_proof_brain("secret-token", "nonce-1")));
    }
}
