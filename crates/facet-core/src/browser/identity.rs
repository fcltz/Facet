use std::f64::consts::PI;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{AppError, AppResult};
use crate::logger::Logger;
use crate::models::profile::{format_serial, profile_label, Profile};

use super::cdp::CdpClient;
use super::extensions::open_extension_page;

pub const IDENTITY_EXTENSION_KEY: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAtr5bFTznIh+hibw0gCemojGQp3gYRrptWk+u6Cd/JpJ6/OPzFnXc2VJcdJa2w6dbidIrcEH1xdKkg1VhbE18MtN+sKUgnsMC7TkqS26rtiSmfS4hqqGALvOLP5Ft5LagjNgLzJ2CVkgCJCpqHT8F61OLKlJGRvSrNlmD/Kva27eBcmpFnmnegr6KXEDHmMuVDtj86ydGJ50pSp/alL8kybfSPyES23L/fNdlrhJeZWIjKfl7agARiAD2UYZfvlNy6p2xxVyCER0JyT35CZAfqX308pdvaTh2/dYhT+dQkFMvfFIOhBDA8oAf1d8YbdXMB3NkLmQGKaBZL9Mk0bhfrQIDAQAB";
pub const IDENTITY_EXTENSION_ID: &str = "gnlbmghdbkjkogijiodkidngibpcdjap";

const ICON_VERSION: u32 = 1;
const PNG_SIZES: &[u32] = &[16, 32, 48, 128];
const ICO_SIZES: &[u32] = &[16, 24, 32, 48, 64, 256];
const LABEL_MAX: usize = 60;

const BOX_W: f64 = 10.0;
const BOX_H: f64 = 16.0;
const TRACKING: f64 = 1.6;
const STROKE: f64 = 2.3;

const TOP_COLOR: [f64; 3] = [124.0, 124.0, 251.0];
const BOTTOM_COLOR: [f64; 3] = [70.0, 70.0, 230.0];

pub fn identity_label(serial: i64, name: &str) -> String {
    let raw = profile_label(serial, name).replace(['\r', '\n', '\t'], " ");
    if raw.chars().count() > LABEL_MAX {
        let mut truncated: String = raw.chars().take(LABEL_MAX - 1).collect();
        truncated.push('…');
        truncated
    } else {
        raw
    }
}

type Point = (f64, f64);

fn arc(cx: f64, cy: f64, rx: f64, ry: f64, from_deg: f64, to_deg: f64, steps: usize) -> Vec<Point> {
    (0..=steps)
        .map(|i| {
            let angle = (from_deg + ((to_deg - from_deg) * (i as f64)) / (steps as f64)) * PI / 180.0;
            (cx + rx * angle.cos(), cy + ry * angle.sin())
        })
        .collect()
}

fn quad(p0: Point, p1: Point, p2: Point, steps: usize) -> Vec<Point> {
    (0..=steps)
        .map(|i| {
            let t = (i as f64) / (steps as f64);
            let a = (1.0 - t) * (1.0 - t);
            let b = 2.0 * (1.0 - t) * t;
            let c = t * t;
            (a * p0.0 + b * p1.0 + c * p2.0, a * p0.1 + b * p1.1 + c * p2.1)
        })
        .collect()
}

fn digit_strokes(ch: char) -> Vec<Vec<Point>> {
    match ch {
        '0' => vec![arc(5.0, 8.0, 3.6, 6.2, 0.0, 360.0, 36)],
        '1' => vec![vec![(2.6, 4.3), (5.7, 1.8), (5.7, 14.2)]],
        '2' => {
            let mut s = arc(5.0, 5.2, 3.4, 3.4, 200.0, 380.0, 18);
            s.push((1.6, 14.2));
            s.push((8.6, 14.2));
            vec![s]
        }
        '3' => vec![
            arc(5.0, 4.95, 3.2, 3.05, 205.0, 450.0, 18),
            arc(5.0, 11.1, 3.5, 3.1, 270.0, 510.0, 18),
        ],
        '4' => vec![vec![(6.8, 14.2), (6.8, 1.8), (1.3, 10.6), (9.0, 10.6)]],
        '5' => vec![
            vec![(8.3, 1.8), (2.4, 1.8), (2.1, 7.5)],
            arc(4.8, 10.3, 3.7, 3.9, 228.0, 510.0, 22),
        ],
        '6' => vec![
            arc(5.0, 10.4, 3.5, 3.8, 0.0, 360.0, 32),
            quad((7.6, 1.9), (1.5, 3.2), (1.5, 10.4), 16),
        ],
        '7' => vec![vec![(1.5, 1.8), (8.5, 1.8), (3.8, 14.2)]],
        '8' => vec![
            arc(5.0, 4.85, 3.0, 3.05, 0.0, 360.0, 28),
            arc(5.0, 11.0, 3.5, 3.2, 0.0, 360.0, 30),
        ],
        '9' => vec![
            arc(5.0, 5.6, 3.5, 3.8, 0.0, 360.0, 32),
            quad((2.4, 14.1), (8.5, 12.8), (8.5, 5.6), 16),
        ],
        _ => Vec::new(),
    }
}

struct Segment {
    ax: f64,
    ay: f64,
    bx: f64,
    by: f64,
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
}

fn layout(text: &str, size: u32) -> (Vec<Segment>, f64) {
    let digits: Vec<char> = text.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return (Vec::new(), 1.0);
    }
    let size_f = size as f64;
    let width = (digits.len() as f64) * BOX_W + ((digits.len().saturating_sub(1)) as f64) * TRACKING;
    let scale = ((size_f * 0.74) / width).min((size_f * 0.56) / BOX_H);
    let radius = (STROKE * scale).max(1.5) / 2.0;
    let offset_x = (size_f - width * scale) / 2.0;
    let offset_y = (size_f - BOX_H * scale) / 2.0;

    let mut segments = Vec::new();
    for (idx, digit) in digits.iter().enumerate() {
        let left = offset_x + (idx as f64) * (BOX_W + TRACKING) * scale;
        for stroke in digit_strokes(*digit) {
            for pair in stroke.windows(2) {
                let ax = left + pair[0].0 * scale;
                let ay = offset_y + pair[0].1 * scale;
                let bx = left + pair[1].0 * scale;
                let by = offset_y + pair[1].1 * scale;
                segments.push(Segment {
                    ax,
                    ay,
                    bx,
                    by,
                    min_x: ax.min(bx) - radius,
                    max_x: ax.max(bx) + radius,
                    min_y: ay.min(by) - radius,
                    max_y: ay.max(by) + radius,
                });
            }
        }
    }
    (segments, radius)
}

fn on_stroke(x: f64, y: f64, segments: &[Segment], radius: f64) -> bool {
    let limit = radius * radius;
    for s in segments {
        if x < s.min_x || x > s.max_x || y < s.min_y || y > s.max_y {
            continue;
        }
        let dx = s.bx - s.ax;
        let dy = s.by - s.ay;
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq == 0.0 {
            0.0
        } else {
            (((x - s.ax) * dx + (y - s.ay) * dy) / len_sq).clamp(0.0, 1.0)
        };
        let px = s.ax + t * dx - x;
        let py = s.ay + t * dy - y;
        if px * px + py * py <= limit {
            return true;
        }
    }
    false
}

fn inside_rounded_square(x: f64, y: f64, size: f64, corner: f64) -> bool {
    let cx = (corner - x).max(0.0).max(x - (size - corner));
    let cy = (corner - y).max(0.0).max(y - (size - corner));
    cx * cx + cy * cy <= corner * corner
}

pub fn render_badge_rgba(size: u32, text: &str) -> Vec<u8> {
    let (segments, radius) = layout(text, size);
    let size_f = size as f64;
    let corner = size_f * 0.22;
    let mut rgba = vec![0u8; (size * size * 4) as usize];

    for y in 0..size {
        for x in 0..size {
            let mut sum = [0.0f64; 4];
            for sy in 0..4 {
                for sx in 0..4 {
                    let px = (x as f64) + ((sx as f64) + 0.5) / 4.0;
                    let py = (y as f64) + ((sy as f64) + 0.5) / 4.0;
                    if !inside_rounded_square(px, py, size_f, corner) {
                        continue;
                    }
                    let ratio = (px + py) / (2.0 * size_f);
                    if on_stroke(px, py, &segments, radius) {
                        sum[0] += 255.0;
                        sum[1] += 255.0;
                        sum[2] += 255.0;
                    } else {
                        for i in 0..3 {
                            sum[i] += TOP_COLOR[i] + (BOTTOM_COLOR[i] - TOP_COLOR[i]) * ratio;
                        }
                    }
                    sum[3] += 255.0;
                }
            }
            let alpha = sum[3] / (16.0 * 255.0);
            let offset = ((y * size + x) * 4) as usize;
            if alpha > 0.0 {
                for i in 0..3 {
                    rgba[offset + i] = (sum[i] / (16.0 * alpha)).round().clamp(0.0, 255.0) as u8;
                }
            }
            rgba[offset + 3] = (sum[3] / 16.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    rgba
}

/// Encodes a rounded purple badge PNG with the profile serial number using the `png` crate.
pub fn badge_png(size: u32, text: &str) -> AppResult<Vec<u8>> {
    let rgba = render_badge_rgba(size, text);
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(Cursor::new(&mut buf), size, size);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| AppError::io(format!("Falha ao codificar cabeçalho PNG: {e}")))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| AppError::io(format!("Falha ao gravar dados PNG: {e}")))?;
    }
    Ok(buf)
}

/// Builds a Windows Vista+ `.ico` container embedding PNG images at standard sizes.
pub fn badge_ico(text: &str, sizes: &[u32]) -> AppResult<Vec<u8>> {
    let sizes = if sizes.is_empty() { ICO_SIZES } else { sizes };
    let mut images = Vec::with_capacity(sizes.len());
    for &size in sizes {
        images.push(badge_png(size, text)?);
    }

    let dir_len = 6 + sizes.len() * 16;
    let total_len: usize = dir_len + images.iter().map(Vec::len).sum::<usize>();
    let mut out = vec![0u8; dir_len];
    out[2..4].copy_from_slice(&1u16.to_le_bytes()); // ICON type
    out[4..6].copy_from_slice(&(sizes.len() as u16).to_le_bytes());

    let mut offset = dir_len as u32;
    for (idx, (&size, img)) in sizes.iter().zip(images.iter()).enumerate() {
        let entry = 6 + idx * 16;
        let dim = if size >= 256 { 0u8 } else { size as u8 };
        out[entry] = dim;
        out[entry + 1] = dim;
        out[entry + 4..entry + 6].copy_from_slice(&1u16.to_le_bytes());
        out[entry + 6..entry + 8].copy_from_slice(&32u16.to_le_bytes());
        out[entry + 8..entry + 12].copy_from_slice(&(img.len() as u32).to_le_bytes());
        out[entry + 12..entry + 16].copy_from_slice(&offset.to_le_bytes());
        offset += img.len() as u32;
    }

    let mut result = Vec::with_capacity(total_len);
    result.extend_from_slice(&out);
    for img in images {
        result.extend_from_slice(&img);
    }
    Ok(result)
}

pub fn identity_service_worker(label: &str) -> String {
    let label_json = serde_json::to_string(label).unwrap_or_else(|_| "\"Facet\"".to_string());
    format!(
        r#"// Gerado pelo Facet: grupo de abas com a identificação do perfil.
const BASE_TITLE = {label_json}
const COLOR = 'purple'
let queue = Promise.resolve()
function enqueue(task) {{
  queue = queue.then(task, task).catch(() => undefined)
  return queue
}}
async function title() {{
  const {{ title }} = await chrome.storage.session.get('title')
  return typeof title === 'string' && title ? title : BASE_TITLE
}}
async function groups() {{
  const {{ groups }} = await chrome.storage.session.get('groups')
  return groups && typeof groups === 'object' ? groups : {{}}
}}
async function groupOf(windowId) {{
  const id = (await groups())[windowId]
  if (typeof id !== 'number') return null
  try {{
    const group = await chrome.tabGroups.get(id)
    return group.windowId === windowId ? group.id : null
  }} catch {{
    return null
  }}
}}
async function addTabs(windowId, tabIds) {{
  if (!tabIds.length) return
  const existing = await groupOf(windowId)
  let groupId
  try {{
    groupId = await chrome.tabs.group(
      existing === null ? {{ tabIds, createProperties: {{ windowId }} }} : {{ groupId: existing, tabIds }},
    )
  }} catch {{
    return
  }}
  const map = await groups()
  map[windowId] = groupId
  await chrome.storage.session.set({{ groups: map }})
  await chrome.tabGroups.update(groupId, {{ title: await title(), color: COLOR }})
}}
async function groupAll() {{
  const windows = await chrome.windows.getAll({{ populate: true, windowTypes: ['normal'] }})
  for (const window of windows) {{
    const loose = (window.tabs || []).filter((tab) => tab.groupId === -1 && !tab.pinned)
    await addTabs(window.id, loose.map((tab) => tab.id))
  }}
}}
chrome.tabs.onCreated.addListener((tab) => {{
  if (tab.groupId === -1 && !tab.pinned) enqueue(() => addTabs(tab.windowId, [tab.id]))
}})
chrome.runtime.onStartup.addListener(() => enqueue(groupAll))
chrome.runtime.onInstalled.addListener(() => enqueue(groupAll))
"#
    )
}

pub fn identity_manifest(label: &str) -> Value {
    let mut icons = serde_json::Map::new();
    for &size in PNG_SIZES {
        icons.insert(size.to_string(), json!(format!("icon{size}.png")));
    }
    let short_name = label.split(" · ").next().unwrap_or(label);
    json!({
        "manifest_version": 3,
        "name": label,
        "short_name": short_name,
        "description": "Identificação do perfil no Facet: grupo de abas e ícone com o número do perfil.",
        "version": "1.0.0",
        "key": IDENTITY_EXTENSION_KEY,
        "minimum_chrome_version": "120",
        "icons": icons,
        "action": {
            "default_title": label,
            "default_icon": { "16": "icon16.png", "32": "icon32.png" }
        },
        "permissions": ["tabGroups", "storage"],
        "background": { "service_worker": "sw.js" }
    })
}

#[derive(Debug, Clone)]
pub struct ProfileIdentityFiles {
    pub label: String,
    pub extension_dir: Option<PathBuf>,
    pub icon_path: PathBuf,
    pub app_id: String,
}

#[derive(Serialize, Deserialize, Default)]
struct IdentityMeta {
    serial: Option<i64>,
    version: Option<u32>,
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> AppResult<()> {
    if let Ok(existing) = fs::read(path) {
        if existing == bytes {
            return Ok(());
        }
    }
    fs::write(path, bytes)?;
    Ok(())
}

pub struct ProfileIdentityStore {
    root: PathBuf,
    logger: Logger,
}

impl ProfileIdentityStore {
    pub fn new(root: impl AsRef<Path>, logger: Logger) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
            logger,
        }
    }

    pub fn directory(&self, profile_id: &str) -> PathBuf {
        self.root.join(profile_id)
    }

    pub fn prepare(
        &self,
        profile: &Profile,
        in_browser: bool,
    ) -> AppResult<ProfileIdentityFiles> {
        let dir = self.directory(&profile.id);
        let extension_dir = dir.join("extension");
        fs::create_dir_all(&extension_dir)?;

        let label = identity_label(profile.serial, &profile.name);
        let text = format_serial(profile.serial);
        let meta_file = dir.join("meta.json");
        let icon_path = dir.join("taskbar.ico");

        let meta: IdentityMeta = fs::read_to_string(&meta_file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let icons_missing = !icon_path.is_file()
            || PNG_SIZES
                .iter()
                .any(|s| !extension_dir.join(format!("icon{s}.png")).is_file());

        if meta.serial != Some(profile.serial)
            || meta.version != Some(ICON_VERSION)
            || icons_missing
        {
            for &size in PNG_SIZES {
                let bytes = badge_png(size, &text)?;
                fs::write(extension_dir.join(format!("icon{size}.png")), bytes)?;
            }
            let ico_bytes = badge_ico(&text, ICO_SIZES)?;
            fs::write(&icon_path, ico_bytes)?;
            let new_meta = IdentityMeta {
                serial: Some(profile.serial),
                version: Some(ICON_VERSION),
            };
            fs::write(&meta_file, serde_json::to_string(&new_meta)?)?;
        }

        let manifest_json = serde_json::to_string_pretty(&identity_manifest(&label))?;
        write_if_changed(&extension_dir.join("manifest.json"), manifest_json.as_bytes())?;
        write_if_changed(
            &extension_dir.join("sw.js"),
            identity_service_worker(&label).as_bytes(),
        )?;

        let ext_str = extension_dir.to_string_lossy();
        let usable = in_browser && !ext_str.contains(',');
        if in_browser && !usable {
            self.logger.warn(
                "Pasta de dados com vírgula: a identificação no navegador fica desligada",
            );
        }

        Ok(ProfileIdentityFiles {
            label,
            extension_dir: usable.then_some(extension_dir),
            icon_path,
            app_id: format!("Facet.Profile.{}", profile.id.replace('-', "")),
        })
    }

    pub fn remove(&self, profile_id: &str) {
        let _ = fs::remove_dir_all(self.directory(profile_id));
    }
}

const UNGROUP_EXPRESSION: &str = r#"(async () => {
  const { groups } = await chrome.storage.session.get('groups')
  const ids = new Set(Object.values(groups || {}))
  const tabs = await chrome.tabs.query({})
  const ours = tabs.filter((tab) => ids.has(tab.groupId)).map((tab) => tab.id)
  if (ours.length) await chrome.tabs.ungroup(ours)
  return ours.length
})()"#;

fn rename_expression(label: &str) -> String {
    let label_json = serde_json::to_string(label).unwrap_or_else(|_| "\"Facet\"".to_string());
    format!(
        r#"(async (title) => {{
  await chrome.storage.session.set({{ title }})
  const {{ groups }} = await chrome.storage.session.get('groups')
  for (const id of new Set(Object.values(groups || {{}}))) {{
    try {{
      await chrome.tabGroups.update(id, {{ title }})
    }} catch {{}}
  }}
  await chrome.action.setTitle({{ title }})
  return true
}})({label_json})"#
    )
}

async fn run_in_identity_page(
    client: &std::sync::Arc<CdpClient>,
    expression: &str,
) -> AppResult<Value> {
    let page = open_extension_page(client, IDENTITY_EXTENSION_ID).await?;
    let res = async {
        for attempt in 0..=3 {
            let response = client
                .send(
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": expression,
                        "awaitPromise": true,
                        "returnByValue": true
                    })),
                    Some(&page.session_id),
                    5000,
                )
                .await?;
            if let Some(exc) = response.get("exceptionDetails") {
                if attempt >= 3 {
                    let text = exc
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Erro na extensão de identificação");
                    return Err(AppError::internal(text));
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                continue;
            }
            return Ok(response.pointer("/result/value").cloned().unwrap_or(Value::Null));
        }
        Ok(Value::Null)
    }
    .await;
    page.close().await;
    res
}

pub async fn ungroup_identity_tabs(client: &std::sync::Arc<CdpClient>) -> AppResult<Value> {
    run_in_identity_page(client, UNGROUP_EXPRESSION).await
}

pub async fn rename_identity(
    client: &std::sync::Arc<CdpClient>,
    label: &str,
) -> AppResult<Value> {
    let expr = rename_expression(label);
    run_in_identity_page(client, &expr).await
}
