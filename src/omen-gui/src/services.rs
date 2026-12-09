use gtk::prelude::*;
use libadwaita as adw;
use adw::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::daemon_client;

#[derive(Debug, Clone, Copy)]
struct ServiceDef {
    name: &'static str,
    unit: &'static str,
    is_user: bool,
    port: Option<u16>,
    desc: &'static str,
}

const KNOWN_SERVICES: &[ServiceDef] = &[
    ServiceDef {
        name: "Ollama AI",
        unit: "ollama.service",
        is_user: false,
        port: Some(11434),
        desc: "Local LLM inference server",
    },
    ServiceDef {
        name: "MariaDB / MySQL",
        unit: "mariadb.service",
        is_user: false,
        port: Some(3306),
        desc: "Relational SQL database server",
    },
    ServiceDef {
        name: "PostgreSQL",
        unit: "postgresql.service",
        is_user: false,
        port: Some(5432),
        desc: "PostgreSQL database server",
    },
    ServiceDef {
        name: "Redis / Valkey",
        unit: "valkey.service",
        is_user: false,
        port: Some(6379),
        desc: "In-memory cache & queue",
    },
    ServiceDef {
        name: "Docker Engine",
        unit: "docker.service",
        is_user: false,
        port: None,
        desc: "Container runtime daemon",
    },
    ServiceDef {
        name: "IG Limit (Phone Guard)",
        unit: "ig-limit.service",
        is_user: true,
        port: None,
        desc: "30m/day Instagram, curfew & DNS guard",
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackendApp {
    id: String,
    name: String,
    directory: String,
    command: String,
    port: Option<u16>,
}

#[derive(Debug, Clone)]
struct ServiceStatus {
    def: ServiceDef,
    installed: bool,
    active: bool,
    memory_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
struct ListeningApp {
    pid: u32,
    proc_name: String,
    port: u16,
    bind_addr: String,
    cmdline: String,
    cwd: String,
    owned_by_user: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct IgLimitStatus {
    connection: String,
    connected: bool,
    limit_seconds: u64,
    #[serde(default)]
    hard_used_seconds: u64,
    #[serde(default = "default_hard_limit")]
    hard_limit_seconds: u64,
    #[serde(default)]
    hard_remaining_seconds: u64,
    #[serde(default)]
    hard_cap_reached: bool,
    #[serde(default)]
    force_locked: bool,
    #[serde(default)]
    phone_lock_remaining_seconds: u64,
    #[serde(default)]
    phone_lock_open_start: Option<String>,
    #[serde(default)]
    phone_lock_open_end: Option<String>,
    #[serde(default)]
    phone_lock_hourly_open_minutes: u64,
    curfew_start: Option<String>,
    curfew_end: Option<String>,
    curfew_active: bool,
    locked: bool,
    #[serde(default = "default_true")]
    limiter_enabled: bool,
    #[serde(default = "default_true")]
    alerts_enabled: bool,
    wifi_endpoint: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_hard_limit() -> u64 {
    7200
}

#[derive(Debug, Clone)]
struct Snapshot {
    services: Vec<ServiceStatus>,
    saved_apps: Vec<BackendApp>,
    pids: HashMap<String, u32>,
    listening: Vec<ListeningApp>,
    cpu_temp_c: Option<f32>,
    ig_limit: Option<IgLimitStatus>,
}

async fn run_cmd(program: &'static str, args: Vec<String>) -> std::io::Result<std::process::Output> {
    daemon_client::get_runtime()
        .spawn(async move { tokio::process::Command::new(program).args(args).output().await })
        .await
        .map_err(std::io::Error::other)?
}

fn config_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".config").join("omenspace")
}

fn state_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local").join("state").join("omenspace")
}

fn backends_file() -> PathBuf {
    config_dir().join("backends.json")
}

fn pids_file() -> PathBuf {
    state_dir().join("backend_pids.json")
}

fn load_saved_apps() -> Vec<BackendApp> {
    fs::read_to_string(backends_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_apps(apps: &[BackendApp]) {
    let path = backends_file();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(apps) {
        let _ = fs::write(path, json);
    }
}

fn load_pids() -> HashMap<String, u32> {
    fs::read_to_string(pids_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_pids(pids: &HashMap<String, u32>) {
    let path = pids_file();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(pids) {
        let _ = fs::write(path, json);
    }
}

fn is_pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{}", pid)).exists()
}

fn read_cpu_temp_c() -> Option<f32> {
    let entries = fs::read_dir("/sys/class/thermal").ok()?;
    let mut max_temp: Option<f32> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let typ = fs::read_to_string(path.join("type")).unwrap_or_default();
        if typ.contains("pkg") || typ.contains("x86") || typ.contains("Tctl") {
            if let Ok(raw) = fs::read_to_string(path.join("temp")) {
                if let Ok(milli) = raw.trim().parse::<f32>() {
                    let c = milli / 1000.0;
                    max_temp = Some(max_temp.map_or(c, |m| m.max(c)));
                }
            }
        }
    }
    max_temp
}

fn query_service_status(def: ServiceDef) -> ServiceStatus {
    let mut cmd = std::process::Command::new("systemctl");
    if def.is_user {
        cmd.arg("--user");
    }
    cmd.args([
        "show",
        def.unit,
        "--property=LoadState,ActiveState,MemoryCurrent",
    ]);

    let mut installed = false;
    let mut active = false;
    let mut memory_bytes = None;

    if let Ok(out) = cmd.output() {
        let txt = String::from_utf8_lossy(&out.stdout);
        for line in txt.lines() {
            if let Some(val) = line.strip_prefix("LoadState=") {
                installed = val != "not-found";
            } else if let Some(val) = line.strip_prefix("ActiveState=") {
                active = val == "active" || val == "activating";
            } else if let Some(val) = line.strip_prefix("MemoryCurrent=") {
                if let Ok(bytes) = val.parse::<u64>() {
                    if bytes < u64::MAX / 2 {
                        memory_bytes = Some(bytes);
                    }
                }
            }
        }
    }

    ServiceStatus {
        def,
        installed,
        active,
        memory_bytes,
    }
}

fn parse_port_from_addr(addr: &str) -> Option<(String, u16)> {
    let idx = addr.rfind(':')?;
    let host = addr[..idx].trim_matches(|c| c == '[' || c == ']');
    let port = addr[idx + 1..].parse::<u16>().ok()?;
    Some((host.to_string(), port))
}

fn scan_listening_apps() -> Vec<ListeningApp> {
    let out = match std::process::Command::new("ss").args(["-tlpnH"]).output() {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let my_uid = unsafe { libc::getuid() };

    let known_ports: HashSet<u16> = KNOWN_SERVICES.iter().filter_map(|s| s.port).collect();
    let ignored_procs = [
        "systemd-resolve",
        "cupsd",
        "adb",
        "omen-space-daem",
        "agy",
        "codium",
    ];

    let mut seen: BTreeMap<(u32, u16), ListeningApp> = BTreeMap::new();

    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let Some((bind_addr, port)) = parse_port_from_addr(cols[3]) else {
            continue;
        };

        let proc_col = cols.get(5).copied().unwrap_or("");
        let Some(pid_pos) = proc_col.find("pid=") else {
            continue;
        };
        let pid_str: String = proc_col[pid_pos + 4..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };

        let proc_name = proc_col.split('"').nth(1).unwrap_or("process").to_string();
        if ignored_procs.iter().any(|ig| proc_name.starts_with(ig)) {
            continue;
        }

        let proc_dir = PathBuf::from(format!("/proc/{}", pid));
        let owned_by_user = fs::metadata(&proc_dir)
            .map(|m| m.uid() == my_uid)
            .unwrap_or(false);

        if !owned_by_user && (known_ports.contains(&port) || port == 53 || port == 631) {
            continue;
        }

        let cmdline = fs::read(proc_dir.join("cmdline"))
            .map(|bytes| {
                bytes
                    .split(|b| *b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_else(|_| proc_name.clone());

        let cwd = fs::read_link(proc_dir.join("cwd"))
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        seen.entry((pid, port)).or_insert(ListeningApp {
            pid,
            proc_name,
            port,
            bind_addr,
            cmdline,
            cwd,
            owned_by_user,
        });
    }

    let mut list: Vec<ListeningApp> = seen.into_values().collect();
    list.sort_by_key(|a| (a.port, a.pid));
    list
}

fn ig_limit_bin() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".local").join("bin").join("ig-limit")
}

fn query_ig_limit() -> Option<IgLimitStatus> {
    let bin = ig_limit_bin();
    if !bin.exists() {
        return None;
    }
    let out = std::process::Command::new(bin)
        .args(["status", "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn format_duration_short(secs: u64) -> String {
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if d > 0 {
        format!("{}d {:02}h", d, h)
    } else if h > 0 {
        format!("{}h {:02}m", h, m)
    } else {
        format!("{}m {:02}s", m, s)
    }
}

async fn collect_snapshot() -> Snapshot {
    daemon_client::get_runtime()
        .spawn_blocking(|| {
            let services: Vec<ServiceStatus> = KNOWN_SERVICES
                .iter()
                .copied()
                .map(query_service_status)
                .filter(|s| s.installed)
                .collect();
            let saved_apps = load_saved_apps();
            let mut pids = load_pids();
            pids.retain(|_, pid| is_pid_alive(*pid));
            save_pids(&pids);
            let listening = scan_listening_apps();
            let cpu_temp_c = read_cpu_temp_c();
            let ig_limit = query_ig_limit();
            Snapshot {
                services,
                saved_apps,
                pids,
                listening,
                cpu_temp_c,
                ig_limit,
            }
        })
        .await
        .unwrap_or_else(|_| Snapshot {
            services: Vec::new(),
            saved_apps: Vec::new(),
            pids: HashMap::new(),
            listening: Vec::new(),
            cpu_temp_c: None,
            ig_limit: None,
        })
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn show_toast(overlay: &adw::ToastOverlay, msg: &str) {
    let toast = adw::Toast::new(msg);
    toast.set_timeout(3);
    overlay.add_toast(toast);
}

fn clear_box(bx: &gtk::Box) {
    while let Some(child) = bx.first_child() {
        bx.remove(&child);
    }
}

fn start_backend_app(app: &BackendApp) -> Result<u32, String> {
    let log_dir = state_dir().join("logs");
    fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
    let log_path = log_dir.join(format!("{}.log", app.id));
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| e.to_string())?;
    let err_file = log_file.try_clone().map_err(|e| e.to_string())?;

    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c")
        .arg(&app.command)
        .current_dir(&app.directory)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(err_file));

    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let child = cmd.spawn().map_err(|e| e.to_string())?;
    let pid = child.id();
    let mut pids = load_pids();
    pids.insert(app.id.clone(), pid);
    save_pids(&pids);
    Ok(pid)
}

fn stop_backend_app(app: &BackendApp, tracked_pid: Option<u32>, listening: &[ListeningApp]) {
    if let Some(pid) = tracked_pid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    if let Some(port) = app.port {
        for l in listening {
            if l.port == port && l.owned_by_user {
                unsafe {
                    libc::kill(l.pid as libc::pid_t, libc::SIGTERM);
                }
            }
        }
    }
    let mut pids = load_pids();
    pids.remove(&app.id);
    save_pids(&pids);
}

pub fn build_page(window: &adw::ApplicationWindow) -> gtk::Box {
    let outer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    let overlay = adw::ToastOverlay::new();
    let page = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .build();
    overlay.set_child(Some(&page));
    outer.append(&overlay);

    // ── Header ────────────────────────────────────────────────────────────────
    let header_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .valign(gtk::Align::Center)
        .build();

    let title_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(3)
        .hexpand(true)
        .build();
    title_box.append(
        &gtk::Label::builder()
            .label("Services & Backends")
            .css_classes(["page-title"])
            .halign(gtk::Align::Start)
            .build(),
    );
    title_box.append(
        &gtk::Label::builder()
            .label("Turn databases & AI daemons on or off, manage your backend apps, and access live local dev ports.")
            .css_classes(["os-section-desc"])
            .halign(gtk::Align::Start)
            .wrap(true)
            .build(),
    );
    header_row.append(&title_box);

    let summary_pill = gtk::Label::builder()
        .label("SCANNING...")
        .css_classes(["badge-warn"])
        .valign(gtk::Align::Center)
        .build();
    header_row.append(&summary_pill);

    let stop_all_btn = gtk::Button::builder()
        .label("Stop All Backends")
        .css_classes(["destructive-action"])
        .tooltip_text("Stop all running system services (Ollama, MariaDB, PostgreSQL, Valkey, Docker)")
        .valign(gtk::Align::Center)
        .build();
    header_row.append(&stop_all_btn);

    let add_btn = gtk::Button::builder()
        .label("+ Add Backend")
        .css_classes(["suggested-action"])
        .valign(gtk::Align::Center)
        .build();
    header_row.append(&add_btn);

    let refresh_btn = gtk::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Refresh services & ports")
        .valign(gtk::Align::Center)
        .build();
    header_row.append(&refresh_btn);

    page.append(&header_row);

    let ig_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .build();
    let services_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .build();
    let saved_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .build();
    let live_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .build();

    page.append(&ig_box);
    page.append(&services_box);
    page.append(&saved_box);
    page.append(&live_box);

    let refreshing = Arc::new(Mutex::new(false));
    let running_units: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let trigger_refresh: Rc<dyn Fn()> = {
        let overlay_w = overlay.downgrade();
        let ig_box = ig_box.clone();
        let services_box = services_box.clone();
        let saved_box = saved_box.clone();
        let live_box = live_box.clone();
        let summary_pill = summary_pill.clone();
        let stop_all_btn = stop_all_btn.clone();
        let refreshing = refreshing.clone();
        let running_units = running_units.clone();

        Rc::new(move || {
            {
                let mut busy = refreshing.lock().unwrap();
                if *busy {
                    return;
                }
                *busy = true;
            }
            let overlay_w = overlay_w.clone();
            let ig_box = ig_box.clone();
            let services_box = services_box.clone();
            let saved_box = saved_box.clone();
            let live_box = live_box.clone();
            let summary_pill = summary_pill.clone();
            let stop_all_btn = stop_all_btn.clone();
            let refreshing = refreshing.clone();
            let running_units = running_units.clone();

            glib::spawn_future_local(async move {
                let snap = collect_snapshot().await;
                *refreshing.lock().unwrap() = false;

                let Some(ov) = overlay_w.upgrade() else {
                    return;
                };

                let active_sys: Vec<String> = snap
                    .services
                    .iter()
                    .filter(|s| s.active && !s.def.is_user)
                    .map(|s| s.def.unit.to_string())
                    .collect();
                stop_all_btn.set_sensitive(!active_sys.is_empty());
                *running_units.lock().unwrap() = active_sys;

                let active_count = snap.services.iter().filter(|s| s.active).count()
                    + snap.listening.iter().filter(|l| l.owned_by_user).count();
                let temp_text = snap
                    .cpu_temp_c
                    .map(|c| format!("  •  {:.0}°C", c))
                    .unwrap_or_default();
                summary_pill.set_label(&format!("{} ACTIVE{}", active_count, temp_text));
                summary_pill.set_css_classes(if active_count > 0 {
                    &["badge-ok"]
                } else {
                    &["badge-warn"]
                });

                let strict_focus = snap
                    .ig_limit
                    .as_ref()
                    .map(|s| s.phone_lock_remaining_seconds > 0)
                    .unwrap_or(false);
                render_ig_timer(&ov, &ig_box, snap.ig_limit.as_ref());
                render_services(&ov, &services_box, &snap.services, strict_focus);
                render_saved_apps(&ov, &saved_box, &snap);
                render_live_apps(&ov, &live_box, &snap.listening);
            });
        })
    };

    {
        let r = trigger_refresh.clone();
        refresh_btn.connect_clicked(move |_| r());
    }

    {
        let overlay_w = overlay.downgrade();
        let running_units = running_units.clone();
        let r = trigger_refresh.clone();
        stop_all_btn.connect_clicked(move |btn| {
            let units = running_units.lock().unwrap().clone();
            if units.is_empty() {
                return;
            }
            btn.set_sensitive(false);
            let overlay_w = overlay_w.clone();
            let r = r.clone();
            glib::spawn_future_local(async move {
                let mut args = vec!["systemctl".to_string(), "stop".to_string()];
                args.extend(units);
                let res = run_cmd("pkexec", args).await;
                if let Some(ov) = overlay_w.upgrade() {
                    match res {
                        Ok(o) if o.status.success() => show_toast(&ov, "All running system backends stopped."),
                        _ => show_toast(&ov, "Stop cancelled or failed."),
                    }
                }
                r();
            });
        });
    }

    {
        let win_w = window.downgrade();
        let overlay_w = overlay.downgrade();
        let r = trigger_refresh.clone();
        add_btn.connect_clicked(move |_| {
            if let (Some(win), Some(ov)) = (win_w.upgrade(), overlay_w.upgrade()) {
                show_add_backend_dialog(&win, &ov, r.clone());
            }
        });
    }

    trigger_refresh();
    let outer_weak = outer.downgrade();
    let r_timer = trigger_refresh.clone();
    glib::timeout_add_local(Duration::from_secs(5), move || {
        let Some(p) = outer_weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if p.root().is_none() {
            return glib::ControlFlow::Break;
        }
        r_timer();
        glib::ControlFlow::Continue
    });

    outer
}

fn wire_ig_btn(
    btn: &gtk::Button,
    overlay: &adw::ToastOverlay,
    container: &gtk::Box,
    args: Vec<String>,
) {
    let ov_w = overlay.downgrade();
    let cont_w = container.downgrade();
    btn.connect_clicked(move |b| {
        b.set_sensitive(false);
        let ov_w = ov_w.clone();
        let cont_w = cont_w.clone();
        let args = args.clone();
        glib::spawn_future_local(async move {
            let bin = ig_limit_bin();
            let res = daemon_client::get_runtime()
                .spawn(async move { tokio::process::Command::new(bin).args(args).output().await })
                .await;
            if let Some(ov) = ov_w.upgrade() {
                match res {
                    Ok(Ok(out)) => {
                        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        let msg = if out.status.success() {
                            if stdout.is_empty() { "Updated Instagram timer.".into() } else { stdout }
                        } else if !stderr.is_empty() {
                            stderr
                        } else {
                            "ig-limit command failed.".into()
                        };
                        show_toast(&ov, &msg);
                    }
                    _ => show_toast(&ov, "Failed to run ig-limit."),
                }
                if let Some(c) = cont_w.upgrade() {
                    let st = daemon_client::get_runtime()
                        .spawn_blocking(query_ig_limit)
                        .await
                        .ok()
                        .flatten();
                    render_ig_timer(&ov, &c, st.as_ref());
                }
            }
        });
    });
}

fn render_ig_timer(overlay: &adw::ToastOverlay, container: &gtk::Box, status: Option<&IgLimitStatus>) {
    clear_box(container);
    let Some(st) = status else {
        return;
    };

    let group = adw::PreferencesGroup::builder()
        .title("Phone Instagram Timer (ig-limit)")
        .description("Controls com.instagram.android & com.instagram.lite on your phone over USB / Wi-Fi ADB.")
        .build();

    let master_row = adw::ActionRow::builder()
        .title("Instagram Limiter")
        .subtitle("Turn daily cap & curfew enforcement ON or OFF (Private DNS & Phone Focus Lock stay active)")
        .build();
    let master_badge = gtk::Label::builder()
        .label(if st.limiter_enabled { "ON" } else { "OFF" })
        .css_classes(if st.limiter_enabled { ["badge-ok"] } else { ["badge-warn"] })
        .valign(gtk::Align::Center)
        .build();
    master_row.add_suffix(&master_badge);
    let master_btn = gtk::Button::builder()
        .label(if st.limiter_enabled { "Turn Off" } else { "Turn On" })
        .css_classes(if st.limiter_enabled { ["destructive-action"] } else { ["suggested-action"] })
        .valign(gtk::Align::Center)
        .build();
    let master_mode = if st.limiter_enabled { "off" } else { "on" };
    wire_ig_btn(&master_btn, overlay, container, vec!["set-enabled".into(), master_mode.into()]);
    master_row.add_suffix(&master_btn);
    group.add(&master_row);

    let conn_label = if st.connected {
        format!("Connected ({})", st.connection)
    } else {
        format!("Phone {}", st.connection)
    };
    let status_sub = format!(
        "2h Max/Day: {} / {} ({} left)  •  Limit: {}  •  {}",
        format_duration_short(st.hard_used_seconds),
        format_duration_short(st.hard_limit_seconds),
        format_duration_short(st.hard_remaining_seconds),
        format_duration_short(st.limit_seconds),
        conn_label
    );

    let main_row = adw::ActionRow::builder()
        .title("Instagram & Instagram Lite")
        .subtitle(status_sub)
        .build();

    let (badge_txt, badge_cls) = if !st.limiter_enabled {
        ("LIMITER OFF", ["badge-warn"])
    } else if st.hard_cap_reached {
        ("2H CAP DONE", ["badge-err"])
    } else if st.curfew_active {
        ("CURFEW", ["badge-err"])
    } else if st.force_locked {
        ("PAUSED", ["badge-warn"])
    } else if st.locked {
        ("LOCKED", ["badge-err"])
    } else {
        ("ACTIVE", ["badge-ok"])
    };

    let badge = gtk::Label::builder()
        .label(badge_txt)
        .css_classes(badge_cls)
        .valign(gtk::Align::Center)
        .build();
    main_row.add_suffix(&badge);

    if !st.limiter_enabled {
        let on_btn = gtk::Button::builder()
            .label("Turn Limiter On")
            .css_classes(["destructive-action"])
            .tooltip_text("Turn Instagram daily cap & curfew enforcement ON")
            .valign(gtk::Align::Center)
            .build();
        wire_ig_btn(&on_btn, overlay, container, vec!["set-enabled".into(), "on".into()]);
        main_row.add_suffix(&on_btn);
    } else if st.hard_cap_reached || st.curfew_active {
        let bypass_btn = gtk::Button::builder()
            .label("Turn IG On")
            .css_classes(["suggested-action"])
            .tooltip_text("Turn Instagram Limiter OFF to unlock Instagram right now")
            .valign(gtk::Align::Center)
            .build();
        wire_ig_btn(&bypass_btn, overlay, container, vec!["set-enabled".into(), "off".into()]);
        main_row.add_suffix(&bypass_btn);
    } else if st.force_locked {
        let resume_btn = gtk::Button::builder()
            .label("Resume")
            .css_classes(["suggested-action"])
            .tooltip_text("Resume using your remaining 2h daily time")
            .valign(gtk::Align::Center)
            .build();
        wire_ig_btn(&resume_btn, overlay, container, vec!["unlock".into()]);
        main_row.add_suffix(&resume_btn);
    } else if st.locked {
        let plus5_btn = gtk::Button::builder()
            .label("+5 Min")
            .tooltip_text("Use 5 min from your remaining 2h daily cap")
            .valign(gtk::Align::Center)
            .build();
        wire_ig_btn(&plus5_btn, overlay, container, vec!["grant".into(), "5".into()]);
        main_row.add_suffix(&plus5_btn);

        let reset_btn = gtk::Button::builder()
            .label("Use Remaining")
            .css_classes(["suggested-action"])
            .tooltip_text("Continue using what is left of your 2h daily cap")
            .valign(gtk::Align::Center)
            .build();
        wire_ig_btn(&reset_btn, overlay, container, vec!["reset-today".into()]);
        main_row.add_suffix(&reset_btn);
    } else {
        let pause_btn = gtk::Button::builder()
            .label("Pause Now")
            .css_classes(["destructive-action"])
            .tooltip_text("Pause Instagram and bank your remaining daily time for later")
            .valign(gtk::Align::Center)
            .build();
        wire_ig_btn(&pause_btn, overlay, container, vec!["lock".into()]);
        main_row.add_suffix(&pause_btn);
    }
    group.add(&main_row);

    // Daily limit preset buttons (2h max)
    let current_mins = st.limit_seconds / 60;
    let limit_row = adw::ActionRow::builder()
        .title("Daily Time Limit (2h Max)")
        .subtitle(format!("Current setting: {} min/day (hard cap: 120 min/day)", current_mins))
        .build();
    for mins in [30u64, 60, 90, 120] {
        let btn = gtk::Button::builder()
            .label(&format!("{}m", mins))
            .valign(gtk::Align::Center)
            .build();
        if current_mins == mins {
            btn.add_css_class("suggested-action");
        }
        wire_ig_btn(
            &btn,
            overlay,
            container,
            vec!["set-limit".into(), mins.to_string()],
        );
        limit_row.add_suffix(&btn);
    }
    group.add(&limit_row);

    // Night curfew toggle + Wi-Fi setup
    let curfew_on = st.curfew_start.is_some() && st.curfew_end.is_some();
    let curfew_label = match (&st.curfew_start, &st.curfew_end) {
        (Some(s), Some(e)) => format!("{} – {} ({})", s, e, if st.curfew_active { "ACTIVE NOW" } else { "scheduled" }),
        _ => "Disabled".to_string(),
    };
    let curfew_row = adw::ActionRow::builder()
        .title("Overnight Curfew")
        .subtitle(format!("Status: {}", curfew_label))
        .build();

    if st.wifi_endpoint.is_none() || (st.connected && st.connection == "usb") {
        let wifi_btn = gtk::Button::builder()
            .label("Sync Wi-Fi ADB")
            .tooltip_text("Enable/refresh wireless ADB on port 5555")
            .valign(gtk::Align::Center)
            .build();
        wire_ig_btn(&wifi_btn, overlay, container, vec!["setup-wifi".into()]);
        curfew_row.add_suffix(&wifi_btn);
    }

    let curfew_btn = gtk::Button::builder()
        .label(if curfew_on { "Turn Off Curfew" } else { "Enable 23:00–07:00" })
        .css_classes(if curfew_on { ["destructive-action"] } else { ["suggested-action"] })
        .valign(gtk::Align::Center)
        .build();
    let curfew_args = if curfew_on {
        vec!["set-curfew".into(), "off".into()]
    } else {
        vec!["set-curfew".into(), "23:00".into(), "07:00".into()]
    };
    wire_ig_btn(&curfew_btn, overlay, container, curfew_args);
    curfew_row.add_suffix(&curfew_btn);
    group.add(&curfew_row);

    let alerts_row = adw::ActionRow::builder()
        .title("Laptop Doomscroll Alerts")
        .subtitle("Shows desktop notification & chime on laptop after 5m continuous phone scrolling (no sirens on phone)")
        .build();
    let test_btn = gtk::Button::builder()
        .label("Test Alert")
        .valign(gtk::Align::Center)
        .build();
    wire_ig_btn(&test_btn, overlay, container, vec!["test-alert".into()]);
    alerts_row.add_suffix(&test_btn);

    let alert_btn = gtk::Button::builder()
        .label(if st.alerts_enabled { "Turn Off Alerts" } else { "Turn On Alerts" })
        .css_classes(if st.alerts_enabled { ["destructive-action"] } else { ["suggested-action"] })
        .valign(gtk::Align::Center)
        .build();
    let alert_mode = if st.alerts_enabled { "off" } else { "on" };
    wire_ig_btn(&alert_btn, overlay, container, vec!["set-alerts".into(), alert_mode.into()]);
    alerts_row.add_suffix(&alert_btn);
    group.add(&alerts_row);

    let phone_lock_active = st.phone_lock_remaining_seconds > 0;
    let mut open_parts: Vec<String> = Vec::new();
    if let (Some(s), Some(e)) = (
        st.phone_lock_open_start.as_deref(),
        st.phone_lock_open_end.as_deref(),
    ) {
        open_parts.push(format!("{}–{}", s, e));
    }
    if st.phone_lock_hourly_open_minutes > 0 {
        open_parts.push(format!(":00–:{:02}/hr", st.phone_lock_hourly_open_minutes));
    }
    let open_win = if open_parts.is_empty() {
        None
    } else {
        Some(open_parts.join(" + "))
    };
    let phone_sub = if phone_lock_active {
        if let Some(ref win) = open_win {
            format!(
                "Strict Focus ACTIVE ({} left, open {}) — cannot unlock early (calls allowed)",
                format_duration_short(st.phone_lock_remaining_seconds),
                win
            )
        } else {
            format!(
                "Strict Focus ACTIVE ({} left) — cannot unlock early (calls allowed)",
                format_duration_short(st.phone_lock_remaining_seconds)
            )
        }
    } else {
        "Lock your phone screen now or pick a strict Day lock (calls stay allowed).".to_string()
    };
    let phone_row = adw::ActionRow::builder()
        .title("Lock Phone Screen")
        .subtitle(phone_sub)
        .build();

    if phone_lock_active {
        let badge_text = if let Some(ref win) = open_win {
            format!(
                "STRICT LOCK ({}, Open {})",
                format_duration_short(st.phone_lock_remaining_seconds),
                win
            )
        } else {
            format!("STRICT LOCK ({})", format_duration_short(st.phone_lock_remaining_seconds))
        };
        let lock_badge = gtk::Label::builder()
            .label(&badge_text)
            .css_classes(["badge-err"])
            .valign(gtk::Align::Center)
            .build();
        phone_row.add_suffix(&lock_badge);
    } else {
        let sleep_btn = gtk::Button::builder()
            .label("Lock Now")
            .valign(gtk::Align::Center)
            .build();
        wire_ig_btn(&sleep_btn, overlay, container, vec!["lock-phone".into()]);
        phone_row.add_suffix(&sleep_btn);
    }

    for (mins, label) in [
        (1440u64, "1d"),
        (4320, "3d"),
        (10080, "7d"),
        (21600, "15d"),
        (43200, "30d"),
    ] {
        if !phone_lock_active || mins * 60 > st.phone_lock_remaining_seconds + 60 {
            let f_btn = gtk::Button::builder()
                .label(label)
                .css_classes(["destructive-action"])
                .valign(gtk::Align::Center)
                .build();
            wire_ig_btn(&f_btn, overlay, container, vec!["focus-lock".into(), mins.to_string()]);
            phone_row.add_suffix(&f_btn);
        }
    }
    group.add(&phone_row);

    let sched_row = adw::ActionRow::builder()
        .title("Scheduled Focus Lock (Open 9–10 AM + 15m/hr)")
        .subtitle("Strict multi-day lock, phone stays open daily 09:00–10:00 AM and 15 min every hour (:00–:15) to check messages.")
        .build();
    let mut added_sched = false;
    for (mins, label) in [
        (10080u64, "7d (9–10 AM + 15m/hr)"),
        (43200, "30d (9–10 AM + 15m/hr)"),
    ] {
        if !phone_lock_active || mins * 60 > st.phone_lock_remaining_seconds + 60 {
            let s_btn = gtk::Button::builder()
                .label(label)
                .css_classes(["destructive-action"])
                .valign(gtk::Align::Center)
                .build();
            wire_ig_btn(
                &s_btn,
                overlay,
                container,
                vec![
                    "focus-lock".into(),
                    mins.to_string(),
                    "--open".into(),
                    "09:00".into(),
                    "10:00".into(),
                    "--hourly-open".into(),
                    "15".into(),
                ],
            );
            sched_row.add_suffix(&s_btn);
            added_sched = true;
        }
    }
    if added_sched {
        group.add(&sched_row);
    }

    container.append(&group);
}

fn run_unit_action_btn(
    btn: &gtk::Button,
    overlay: &adw::ToastOverlay,
    container: &gtk::Box,
    unit: &'static str,
    is_user: bool,
    action: &'static str,
    name: &'static str,
    done_verb: &'static str,
) {
    let ov_w = overlay.downgrade();
    let cont_w = container.downgrade();
    btn.connect_clicked(move |b| {
        b.set_sensitive(false);
        let ov_w = ov_w.clone();
        let cont_w = cont_w.clone();
        glib::spawn_future_local(async move {
            let res = if is_user {
                run_cmd("systemctl", vec!["--user".into(), action.into(), unit.into()]).await
            } else {
                run_cmd("pkexec", vec!["systemctl".into(), action.into(), unit.into()]).await
            };
            if let Some(ov) = ov_w.upgrade() {
                match res {
                    Ok(o) if o.status.success() => show_toast(&ov, &format!("{} {}.", name, done_verb)),
                    _ => show_toast(&ov, &format!("Failed to {} {} (cancelled or error).", action, name)),
                }
                if let Some(c) = cont_w.upgrade() {
                    let updated: Vec<ServiceStatus> = daemon_client::get_runtime()
                        .spawn_blocking(|| {
                            KNOWN_SERVICES
                                .iter()
                                .copied()
                                .map(query_service_status)
                                .filter(|s| s.installed)
                                .collect()
                        })
                        .await
                        .unwrap_or_default();
                    let strict = daemon_client::get_runtime()
                        .spawn_blocking(query_ig_limit)
                        .await
                        .ok()
                        .flatten()
                        .map(|s| s.phone_lock_remaining_seconds > 0)
                        .unwrap_or(false);
                    render_services(&ov, &c, &updated, strict);
                }
            }
        });
    });
}

fn render_services(
    overlay: &adw::ToastOverlay,
    container: &gtk::Box,
    services: &[ServiceStatus],
    strict_focus: bool,
) {
    clear_box(container);
    let group = adw::PreferencesGroup::builder()
        .title("System & Background Services")
        .description("Toggle databases, Ollama AI, and background tools on or off cleanly.")
        .build();

    for svc in services {
        let port_str = svc
            .def
            .port
            .map(|p| format!("  •  Port {}", p))
            .unwrap_or_default();
        let mem_str = if svc.active {
            svc.memory_bytes
                .map(|b| format!("  •  {}", format_bytes(b)))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let subtitle = format!("{}{}{}", svc.def.desc, port_str, mem_str);

        let row = adw::ActionRow::builder()
            .title(svc.def.name)
            .subtitle(subtitle)
            .build();

        let badge = gtk::Label::builder()
            .label(if svc.active { "RUNNING" } else { "OFF" })
            .css_classes(if svc.active { ["badge-ok"] } else { ["badge-err"] })
            .valign(gtk::Align::Center)
            .build();
        row.add_suffix(&badge);

        let action = if svc.active { "stop" } else { "start" };
        let verb = if svc.active { "stopped" } else { "started" };
        let toggle_btn = gtk::Button::builder()
            .label(if svc.active { "Turn Off" } else { "Turn On" })
            .css_classes(if svc.active {
                ["destructive-action"]
            } else {
                ["suggested-action"]
            })
            .valign(gtk::Align::Center)
            .build();
        run_unit_action_btn(&toggle_btn, overlay, container, svc.def.unit, svc.def.is_user, action, svc.def.name, verb);
        if svc.def.unit == "ig-limit.service" && svc.active && strict_focus {
            toggle_btn.set_sensitive(false);
            toggle_btn.set_tooltip_text(Some("Locked during active Phone Focus Lock"));
        }
        row.add_suffix(&toggle_btn);

        if svc.active {
            let restart_btn = gtk::Button::builder()
                .icon_name("view-refresh-symbolic")
                .tooltip_text("Restart service")
                .valign(gtk::Align::Center)
                .build();
            run_unit_action_btn(&restart_btn, overlay, container, svc.def.unit, svc.def.is_user, "restart", svc.def.name, "restarted");
            row.add_suffix(&restart_btn);
        }

        group.add(&row);
    }

    container.append(&group);
}

fn render_saved_apps(overlay: &adw::ToastOverlay, container: &gtk::Box, snap: &Snapshot) {
    clear_box(container);
    let group = adw::PreferencesGroup::builder()
        .title("My Backend Apps")
        .description("Saved Node/Python/Go/Rust apps you can launch, stop, or open in one click.")
        .build();

    if snap.saved_apps.is_empty() {
        let empty = adw::ActionRow::builder()
            .title("No backend apps saved yet")
            .subtitle("Click '+ Add Backend' above to register any project (e.g. npm run dev, python3 app.py).")
            .build();
        group.add(&empty);
        container.append(&group);
        return;
    }

    for app in &snap.saved_apps {
        let tracked_pid = snap.pids.get(&app.id).copied().filter(|p| is_pid_alive(*p));
        let port_running = app
            .port
            .map(|p| snap.listening.iter().any(|l| l.port == p))
            .unwrap_or(false);
        let is_running = tracked_pid.is_some() || port_running;

        let port_txt = app
            .port
            .map(|p| format!("Port {}  •  ", p))
            .unwrap_or_default();
        let sub = format!("{}{}  •  {}", port_txt, app.command, app.directory);

        let row = adw::ActionRow::builder()
            .title(&app.name)
            .subtitle(sub)
            .build();

        let badge = gtk::Label::builder()
            .label(if is_running { "RUNNING" } else { "STOPPED" })
            .css_classes(if is_running { ["badge-ok"] } else { ["badge-err"] })
            .valign(gtk::Align::Center)
            .build();
        row.add_suffix(&badge);

        if is_running {
            if let Some(port) = app.port {
                let open_btn = gtk::Button::builder()
                    .label("Open")
                    .valign(gtk::Align::Center)
                    .build();
                open_btn.connect_clicked(move |_| {
                    let _ = std::process::Command::new("xdg-open")
                        .arg(format!("http://127.0.0.1:{}", port))
                        .spawn();
                });
                row.add_suffix(&open_btn);
            }
        }

        let toggle_btn = gtk::Button::builder()
            .label(if is_running { "Turn Off" } else { "Turn On" })
            .css_classes(if is_running {
                ["destructive-action"]
            } else {
                ["suggested-action"]
            })
            .valign(gtk::Align::Center)
            .build();

        let ov_w = overlay.downgrade();
        let app_c = app.clone();
        let listening_c = snap.listening.clone();
        let cont_w = container.downgrade();
        toggle_btn.connect_clicked(move |btn| {
            btn.set_sensitive(false);
            if is_running {
                stop_backend_app(&app_c, tracked_pid, &listening_c);
                if let Some(ov) = ov_w.upgrade() {
                    show_toast(&ov, &format!("Stopped {}.", app_c.name));
                }
            } else {
                match start_backend_app(&app_c) {
                    Ok(pid) => {
                        if let Some(ov) = ov_w.upgrade() {
                            show_toast(&ov, &format!("Started {} (PID {}).", app_c.name, pid));
                        }
                    }
                    Err(e) => {
                        if let Some(ov) = ov_w.upgrade() {
                            show_toast(&ov, &format!("Start failed: {}", e));
                        }
                    }
                }
            }
            let ov_w = ov_w.clone();
            let cont_w = cont_w.clone();
            glib::spawn_future_local(async move {
                glib::timeout_future(Duration::from_millis(450)).await;
                if let (Some(ov), Some(c)) = (ov_w.upgrade(), cont_w.upgrade()) {
                    let s = collect_snapshot().await;
                    render_saved_apps(&ov, &c, &s);
                }
            });
        });
        row.add_suffix(&toggle_btn);

        let log_btn = gtk::Button::builder()
            .icon_name("text-x-generic-symbolic")
            .tooltip_text("Open app logs")
            .valign(gtk::Align::Center)
            .build();
        let app_id = app.id.clone();
        let ov_w_log = overlay.downgrade();
        log_btn.connect_clicked(move |_| {
            let log_path = state_dir().join("logs").join(format!("{}.log", app_id));
            if log_path.exists() {
                let _ = std::process::Command::new("xdg-open").arg(&log_path).spawn();
            } else if let Some(ov) = ov_w_log.upgrade() {
                show_toast(&ov, "No log file yet (start the app first).");
            }
        });
        row.add_suffix(&log_btn);

        let del_btn = gtk::Button::builder()
            .icon_name("user-trash-symbolic")
            .tooltip_text("Remove saved backend")
            .valign(gtk::Align::Center)
            .build();
        let del_id = app.id.clone();
        let ov_w_del = overlay.downgrade();
        let cont_w_del = container.downgrade();
        del_btn.connect_clicked(move |_| {
            let mut apps = load_saved_apps();
            apps.retain(|a| a.id != del_id);
            save_apps(&apps);
            let ov_w = ov_w_del.clone();
            let cont_w = cont_w_del.clone();
            glib::spawn_future_local(async move {
                if let (Some(ov), Some(c)) = (ov_w.upgrade(), cont_w.upgrade()) {
                    let s = collect_snapshot().await;
                    render_saved_apps(&ov, &c, &s);
                }
            });
        });
        row.add_suffix(&del_btn);

        group.add(&row);
    }

    container.append(&group);
}

fn render_live_apps(overlay: &adw::ToastOverlay, container: &gtk::Box, listening: &[ListeningApp]) {
    clear_box(container);
    let group = adw::PreferencesGroup::builder()
        .title("Live Listening Ports (Auto-Detected)")
        .description("Any backend or dev server currently running on this laptop shows up here automatically.")
        .build();

    if listening.is_empty() {
        let empty = adw::ActionRow::builder()
            .title("No active user backend ports detected")
            .subtitle("Start any app (e.g. Express, FastAPI, Vite, Go, Rust) and it will appear here.")
            .build();
        group.add(&empty);
        container.append(&group);
        return;
    }

    for app in listening {
        let title = format!("{}  •  :{}", app.proc_name, app.port);
        let dir_hint = if app.cwd.is_empty() {
            String::new()
        } else {
            format!("  •  {}", app.cwd)
        };
        let cmd_short = if app.cmdline.len() > 70 {
            format!("{}...", &app.cmdline[..70])
        } else {
            app.cmdline.clone()
        };
        let sub = format!(
            "PID {}  •  {}:{}{}  •  {}",
            app.pid, app.bind_addr, app.port, dir_hint, cmd_short
        );

        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(sub)
            .build();

        let open_btn = gtk::Button::builder()
            .label("Open")
            .valign(gtk::Align::Center)
            .build();
        let port = app.port;
        open_btn.connect_clicked(move |_| {
            let _ = std::process::Command::new("xdg-open")
                .arg(format!("http://127.0.0.1:{}", port))
                .spawn();
        });
        row.add_suffix(&open_btn);

        if app.owned_by_user {
            let stop_btn = gtk::Button::builder()
                .label("Stop")
                .css_classes(["destructive-action"])
                .valign(gtk::Align::Center)
                .build();
            let pid = app.pid;
            let name = app.proc_name.clone();
            let ov_w = overlay.downgrade();
            let cont_w = container.downgrade();
            stop_btn.connect_clicked(move |btn| {
                btn.set_sensitive(false);
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
                if let Some(ov) = ov_w.upgrade() {
                    show_toast(&ov, &format!("Sent SIGTERM to {} (PID {}).", name, pid));
                }
                let ov_w = ov_w.clone();
                let cont_w = cont_w.clone();
                glib::spawn_future_local(async move {
                    glib::timeout_future(Duration::from_millis(450)).await;
                    if let (Some(ov), Some(c)) = (ov_w.upgrade(), cont_w.upgrade()) {
                        let s = collect_snapshot().await;
                        render_live_apps(&ov, &c, &s.listening);
                    }
                });
            });
            row.add_suffix(&stop_btn);
        } else {
            let sys_badge = gtk::Label::builder()
                .label("SYSTEM")
                .css_classes(["badge-warn"])
                .valign(gtk::Align::Center)
                .build();
            row.add_suffix(&sys_badge);
        }

        group.add(&row);
    }

    container.append(&group);
}

fn show_add_backend_dialog(
    window: &adw::ApplicationWindow,
    overlay: &adw::ToastOverlay,
    on_added: Rc<dyn Fn()>,
) {
    let dialog = adw::MessageDialog::builder()
        .heading("Add Backend App")
        .body("Register any local backend or dev server so you can turn it on/off from OMEN Space.")
        .transient_for(window)
        .build();

    dialog.add_response("cancel", "Cancel");
    dialog.add_response("save", "Save");
    dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("save"));
    dialog.set_close_response("cancel");

    let vbox = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .margin_top(8)
        .build();

    let name_entry = gtk::Entry::builder()
        .placeholder_text("Name (e.g. Portfolio Backend)")
        .build();
    let dir_entry = gtk::Entry::builder()
        .placeholder_text("Folder path (e.g. /home/niteshxe.dev/Desktop/portfoilio/backend)")
        .build();
    let cmd_entry = gtk::Entry::builder()
        .placeholder_text("Start command (e.g. npm run dev or python3 main.py)")
        .build();
    let port_entry = gtk::Entry::builder()
        .placeholder_text("Port (optional, e.g. 5000)")
        .build();

    vbox.append(&name_entry);
    vbox.append(&dir_entry);
    vbox.append(&cmd_entry);
    vbox.append(&port_entry);
    dialog.set_extra_child(Some(&vbox));

    let ov_w = overlay.downgrade();
    dialog.connect_response(None, move |d, resp| {
        if resp == "save" {
            let name = name_entry.text().trim().to_string();
            let directory = dir_entry.text().trim().to_string();
            let command = cmd_entry.text().trim().to_string();
            let port_raw = port_entry.text().trim().to_string();
            let port = if port_raw.is_empty() {
                None
            } else {
                match port_raw.parse::<u16>() {
                    Ok(p) if p > 0 => Some(p),
                    _ => {
                        if let Some(ov) = ov_w.upgrade() {
                            show_toast(&ov, "Invalid port number (must be 1-65535).");
                        }
                        d.close();
                        return;
                    }
                }
            };

            if name.is_empty() || command.is_empty() || !Path::new(&directory).is_dir() {
                if let Some(ov) = ov_w.upgrade() {
                    show_toast(&ov, "Enter a valid name, existing folder path, and command.");
                }
                d.close();
                return;
            }

            let slug: String = name
                .to_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_secs())
                .unwrap_or(0);
            let mut apps = load_saved_apps();
            apps.push(BackendApp {
                id: format!("{}-{}", slug.trim_matches('-'), ts),
                name,
                directory,
                command,
                port,
            });
            save_apps(&apps);
            on_added();
        }
        d.close();
    });

    dialog.present();
}
