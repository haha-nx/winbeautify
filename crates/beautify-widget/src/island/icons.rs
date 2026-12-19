//! Real software icon loader & bitmap cache for Dynamic Island AI agent badges.
//!
//! Resolution order per task:
//! 1. Live running executable's Win32 icon via `pid` (`QueryFullProcessImageNameW` + `ExtractIconExW`)
//! 2. Well-known local install paths on Windows (`icon.png` / `icon.ico` / `Cursor.exe`)
//! 3. Genuine icons bundled from official desktop packages (`assets/agent-icons/*.png`)
//! 4. Standard Windows stock application icon (`SIID_APPLICATION`)

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use beautify_core::model::{AgentSource, AgentTask};
use beautify_ui::images::bitmap_from_bytes;
use windows::core::PCWSTR;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Direct2D::{ID2D1Bitmap, ID2D1RenderTarget};
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapPaletteTypeCustom,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{
    ExtractIconExW, SHGetStockIconInfo, SHGSI_ICON, SHGSI_LARGEICON, SHSTOCKICONINFO,
    SIID_APPLICATION,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, HICON};

const ICON_ANTIGRAVITY: &[u8] = include_bytes!("../../assets/agent-icons/antigravity.png");
const ICON_DSH: &[u8] = include_bytes!("../../assets/agent-icons/dsh.png");
const ICON_CLAUDE: &[u8] = include_bytes!("../../assets/agent-icons/claude.png");
const ICON_CODEX: &[u8] = include_bytes!("../../assets/agent-icons/codex.png");

pub struct AgentIconCache {
    generation: u64,
    entries: HashMap<String, Option<ID2D1Bitmap>>,
}

impl Default for AgentIconCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentIconCache {
    pub fn new() -> Self {
        Self {
            generation: 0,
            entries: HashMap::new(),
        }
    }

    /// Resolve and cache the real software bitmap for `task`.
    ///
    /// # Safety
    ///
    /// Caller must run on a COM-initialized thread whose `target` and `wic` remain valid.
    pub unsafe fn get(
        &mut self,
        target: &ID2D1RenderTarget,
        wic: &IWICImagingFactory,
        generation: u64,
        task: &AgentTask,
    ) -> Option<&ID2D1Bitmap> {
        if self.generation != generation {
            self.entries.clear();
            self.generation = generation;
        }
        let icon_source = effective_icon_source(task.source);
        // ChatGPT tasks often attach to browser tabs or WindowsApps aliases whose
        // executable icon differs from OpenAI's icon; always share Codex's icon.
        let exe_path = (task.source != AgentSource::ChatGpt && task.pid != 0)
            .then(|| process_exe_path(task.pid))
            .flatten()
            .filter(|p| !is_generic_shell_exe(p));
        let key = match exe_path.as_ref() {
            Some(path) => format!("exe:{}", path.to_string_lossy().to_ascii_lowercase()),
            None => format!("src:{}", icon_source.id()),
        };

        if !self.entries.contains_key(&key) {
            let bmp = unsafe { load_icon_bitmap(target, wic, icon_source, exe_path.as_deref()) };
            self.entries.insert(key.clone(), bmp);
        }
        self.entries.get(&key).and_then(|opt| opt.as_ref())
    }
}

fn is_generic_shell_exe(path: &Path) -> bool {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        stem.as_str(),
        "cmd" | "pwsh" | "powershell" | "windowsterminal" | "wt" | "conhost" | "node" | "python"
    )
}

fn process_exe_path(pid: u32) -> Option<PathBuf> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_ok();
    unsafe {
        let _ = CloseHandle(handle);
    }
    if !ok || len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(
        &buf[..len as usize],
    )))
}

unsafe fn load_icon_bitmap(
    target: &ID2D1RenderTarget,
    wic: &IWICImagingFactory,
    source: AgentSource,
    exe_path: Option<&Path>,
) -> Option<ID2D1Bitmap> {
    if let Some(path) = exe_path {
        if let Some(bmp) = unsafe { bitmap_from_file_or_exe(target, wic, path) } {
            return Some(bmp);
        }
    }
    for cand in local_asset_candidates(source) {
        if cand.is_file() {
            if let Some(bmp) = unsafe { bitmap_from_file_or_exe(target, wic, &cand) } {
                return Some(bmp);
            }
        }
    }
    if let Some(bytes) = bundled_icon_bytes(source) {
        if let Some(bmp) = unsafe { bitmap_from_bytes(target, wic, bytes) } {
            return Some(bmp);
        }
    }
    unsafe { bitmap_from_stock_app_icon(target, wic) }
}

fn effective_icon_source(source: AgentSource) -> AgentSource {
    match source {
        AgentSource::ChatGpt => AgentSource::Codex,
        other => other,
    }
}

fn bundled_icon_bytes(source: AgentSource) -> Option<&'static [u8]> {
    match effective_icon_source(source) {
        AgentSource::Antigravity => Some(ICON_ANTIGRAVITY),
        AgentSource::Dsh => Some(ICON_DSH),
        AgentSource::Claude => Some(ICON_CLAUDE),
        AgentSource::Codex => Some(ICON_CODEX),
        AgentSource::ChatGpt | AgentSource::Cursor | AgentSource::Custom => None,
    }
}

fn local_asset_candidates(source: AgentSource) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return out;
    };
    match effective_icon_source(source) {
        AgentSource::Antigravity => {
            out.push(local.join(r"Programs\antigravity\resources\app.asar.unpacked\icon.ico"));
            out.push(local.join(r"Programs\antigravity\Antigravity.exe"));
        }
        AgentSource::Dsh => {
            out.push(local.join(r"Programs\DeepSeek Harness\resources\icon.png"));
            out.push(local.join(r"Programs\DeepSeek Harness\DeepSeek Harness.exe"));
        }
        AgentSource::Cursor => {
            out.push(local.join(r"Programs\cursor\resources\app\resources\win32\code.ico"));
            out.push(local.join(r"Programs\cursor\Cursor.exe"));
        }
        AgentSource::Claude => {
            out.push(local.join(r"AnthropicClaude\Claude.exe"));
            out.push(local.join(r"Programs\Claude\Claude.exe"));
        }
        AgentSource::Codex | AgentSource::ChatGpt | AgentSource::Custom => {}
    }
    out
}

unsafe fn bitmap_from_file_or_exe(
    target: &ID2D1RenderTarget,
    wic: &IWICImagingFactory,
    path: &Path,
) -> Option<ID2D1Bitmap> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "png" | "ico" | "bmp" | "jpg" | "jpeg") {
        if let Ok(bytes) = std::fs::read(path) {
            if let Some(bmp) = unsafe { bitmap_from_bytes(target, wic, &bytes) } {
                return Some(bmp);
            }
        }
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut large = HICON::default();
    let count = unsafe { ExtractIconExW(PCWSTR(wide.as_ptr()), 0, Some(&mut large), None, 1) };
    if count == 0 || large.is_invalid() {
        return None;
    }
    let res = unsafe { bitmap_from_hicon(target, wic, large) };
    unsafe {
        let _ = DestroyIcon(large);
    }
    res
}

unsafe fn bitmap_from_stock_app_icon(
    target: &ID2D1RenderTarget,
    wic: &IWICImagingFactory,
) -> Option<ID2D1Bitmap> {
    let mut info = SHSTOCKICONINFO {
        cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32,
        ..Default::default()
    };
    unsafe { SHGetStockIconInfo(SIID_APPLICATION, SHGSI_ICON | SHGSI_LARGEICON, &mut info).ok()? };
    if info.hIcon.is_invalid() {
        return None;
    }
    let res = unsafe { bitmap_from_hicon(target, wic, info.hIcon) };
    unsafe {
        let _ = DestroyIcon(info.hIcon);
    }
    res
}

unsafe fn bitmap_from_hicon(
    target: &ID2D1RenderTarget,
    wic: &IWICImagingFactory,
    hicon: HICON,
) -> Option<ID2D1Bitmap> {
    let wic_bmp = unsafe { wic.CreateBitmapFromHICON(hicon) }.ok()?;
    let converter = unsafe { wic.CreateFormatConverter() }.ok()?;
    unsafe {
        converter
            .Initialize(
                &wic_bmp,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        target.CreateBitmapFromWicBitmap(&converter, None).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chatgpt_uses_same_bundled_icon_as_codex() {
        assert_eq!(
            effective_icon_source(AgentSource::ChatGpt),
            AgentSource::Codex
        );
        assert_eq!(
            bundled_icon_bytes(AgentSource::ChatGpt),
            bundled_icon_bytes(AgentSource::Codex)
        );
        assert!(local_asset_candidates(AgentSource::ChatGpt).is_empty());
    }
}
