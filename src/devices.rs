//! Phone simulators beside the editor: the iOS Simulator (Xcode's `xcrun simctl`) and the
//! Android Emulator (the Android SDK's `emulator` and `adb`).
//!
//! The panel lists the simulators and emulators that are installed, boots and shuts them down,
//! shows a live picture of the running screen, and builds and runs the open project on the
//! chosen device (Xcode, Gradle, Flutter, React Native, Expo and Capacitor projects).
//! Android screens take clicks, drags, scrolling and typing through `adb shell input`;
//! iOS has no such command, so clicking the picture brings the Simulator window forward.
//!
//! Every external command runs on a background thread and reports back over a channel.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, FontId, RichText, ScrollArea, Sense, Ui, Vec2};

use crate::icons::{self, Icon};

// ------------------------------------------------------------------ devices

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Platform {
    Ios,
    Android,
}

impl Platform {
    pub fn label(self) -> &'static str {
        match self {
            Platform::Ios => "iOS",
            Platform::Android => "Android",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Off,
    Booting,
    On,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub platform: Platform,
    /// Stable key: the iOS UDID, `avd:<name>` for an Android virtual device, or the adb serial
    /// of a phone plugged in over USB.
    pub key: String,
    pub name: String,
    /// "iOS 18.2", "Android emulator", "USB device"…
    pub detail: String,
    pub state: State,
    /// Android virtual device name (emulators only).
    pub avd: Option<String>,
    /// adb serial while an Android device is connected.
    pub serial: Option<String>,
}

impl Device {
    /// The id that command line tools want: UDID on iOS, adb serial on Android.
    pub fn target_id(&self) -> Option<&str> {
        match self.platform {
            Platform::Ios => Some(&self.key),
            Platform::Android => self.serial.as_deref(),
        }
    }
}

/// Where the command line tools are. Found once, then kept.
#[derive(Clone, Debug, Default)]
pub struct Tools {
    pub xcrun: Option<PathBuf>,
    pub adb: Option<PathBuf>,
    pub emulator: Option<PathBuf>,
    pub sdk: Option<PathBuf>,
    /// PATH to give child processes (the login shell's PATH plus the SDK's tool folders).
    pub path: Option<String>,
    pub java_home: Option<PathBuf>,
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

pub fn find_tools() -> Tools {
    let base_path = crate::claude::login_path().or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
    let path_dirs: Vec<PathBuf> = std::env::split_paths(&base_path).collect();
    let on_path = |name: &str| path_dirs.iter().map(|d| d.join(exe(name))).find(|p| p.is_file());

    // Android SDK: the usual environment variables, then where Android Studio puts it.
    let mut sdk_candidates: Vec<PathBuf> = ["ANDROID_HOME", "ANDROID_SDK_ROOT"].iter().filter_map(|v| std::env::var_os(v)).map(PathBuf::from).collect();
    if let Some(h) = home() {
        sdk_candidates.push(h.join("Library/Android/sdk"));
        sdk_candidates.push(h.join("Android/Sdk"));
        sdk_candidates.push(h.join("AppData/Local/Android/Sdk"));
    }
    let mut sdk = sdk_candidates.into_iter().find(|p| p.join("platform-tools").join(exe("adb")).is_file() || p.join("emulator").join(exe("emulator")).is_file());
    let mut adb = sdk.as_ref().map(|s| s.join("platform-tools").join(exe("adb"))).filter(|p| p.is_file()).or_else(|| on_path("adb"));
    let emulator = sdk.as_ref().map(|s| s.join("emulator").join(exe("emulator"))).filter(|p| p.is_file()).or_else(|| on_path("emulator"));
    if sdk.is_none() {
        // adb on PATH from a symlinked SDK: <sdk>/platform-tools/adb
        sdk = adb.as_ref().and_then(|a| std::fs::canonicalize(a).ok()).and_then(|a| a.parent()?.parent().map(Path::to_path_buf)).filter(|s| s.join("platform-tools").is_dir());
    }
    if adb.is_none() {
        adb = sdk.as_ref().map(|s| s.join("platform-tools").join(exe("adb"))).filter(|p| p.is_file());
    }
    let xcrun = on_path("xcrun").or_else(|| Some(PathBuf::from("/usr/bin/xcrun")).filter(|p| p.is_file()));

    let mut dirs: Vec<PathBuf> = vec![];
    for t in [&adb, &emulator].into_iter().flatten() {
        if let Some(d) = t.parent() {
            dirs.push(d.to_path_buf());
        }
    }
    if let Some(s) = &sdk {
        dirs.push(s.join("cmdline-tools/latest/bin"));
    }
    if let Some(h) = home() {
        // Flutter and friends are often installed here without being on the GUI app's PATH.
        for d in ["flutter/bin", "development/flutter/bin", "fvm/default/bin", ".pub-cache/bin"] {
            let p = h.join(d);
            if p.is_dir() {
                dirs.push(p);
            }
        }
    }
    for d in ["/opt/homebrew/bin", "/usr/local/bin"] {
        dirs.push(PathBuf::from(d));
    }
    let mut all: Vec<PathBuf> = path_dirs.clone();
    for d in dirs {
        if !all.contains(&d) {
            all.push(d);
        }
    }
    let path = std::env::join_paths(all).ok().map(|p| p.to_string_lossy().into_owned());

    // Gradle needs a JDK; Android Studio ships one.
    let java_home = std::env::var_os("JAVA_HOME").map(PathBuf::from).or_else(|| {
        [
            "/Applications/Android Studio.app/Contents/jbr/Contents/Home",
            "/Applications/Android Studio Preview.app/Contents/jbr/Contents/Home",
            "/opt/android-studio/jbr",
        ]
        .iter()
        .map(PathBuf::from)
        .chain(home().map(|h| h.join("Applications/Android Studio.app/Contents/jbr/Contents/Home")))
        .find(|p| p.join("bin").join(exe("java")).is_file())
    });
    Tools { xcrun, adb, emulator, sdk, path, java_home }
}

impl Tools {
    fn cmd(&self, program: &Path) -> Command {
        let mut c = Command::new(program);
        if let Some(p) = &self.path {
            c.env("PATH", p);
        }
        if let Some(s) = &self.sdk {
            c.env("ANDROID_HOME", s);
        }
        if let Some(j) = &self.java_home {
            c.env("JAVA_HOME", j);
        }
        c.stdin(Stdio::null());
        c
    }

    fn output(&self, program: &Path, args: &[&str]) -> Result<String, String> {
        let out = self.cmd(program).args(args).stderr(Stdio::piped()).stdout(Stdio::piped()).output().map_err(|e| format!("{}: {e}", program.display()))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let err = if err.is_empty() { String::from_utf8_lossy(&out.stdout).trim().to_string() } else { err };
            Err(err.lines().last().unwrap_or("failed").to_string())
        }
    }

    fn adb(&self, serial: &str, args: &[&str]) -> Result<String, String> {
        let adb = self.adb.as_ref().ok_or("adb was not found")?;
        let mut a = vec!["-s", serial];
        a.extend_from_slice(args);
        self.output(adb, &a)
    }
}

// ------------------------------------------------------------------ parsing command output

/// "com.apple.CoreSimulator.SimRuntime.iOS-18-2" -> "iOS 18.2"
pub fn runtime_label(key: &str) -> String {
    let s = key.rsplit('.').next().unwrap_or(key);
    match s.split_once('-') {
        Some((os, ver)) => format!("{} {}", if os == "xrOS" { "visionOS" } else { os }, ver.replace('-', ".")),
        None => s.to_string(),
    }
}

fn runtime_rank(label: &str) -> (u8, Vec<u32>) {
    let os = match label.split(' ').next().unwrap_or("") {
        "iOS" => 0,
        "visionOS" => 1,
        "watchOS" => 2,
        "tvOS" => 3,
        _ => 4,
    };
    let ver = label.split(' ').nth(1).unwrap_or("").split('.').filter_map(|v| v.parse().ok()).collect();
    (os, ver)
}

/// Parse `xcrun simctl list devices available --json`. Newest runtimes first, iOS before the rest.
pub fn parse_simctl(json: &str) -> Result<Vec<Device>, String> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("simctl: {e}"))?;
    let map = v.get("devices").and_then(|d| d.as_object()).ok_or("simctl: no devices in its output")?;
    let mut out: Vec<(String, Device)> = vec![];
    for (runtime, list) in map {
        let label = runtime_label(runtime);
        for d in list.as_array().into_iter().flatten() {
            if d.get("isAvailable").and_then(|a| a.as_bool()) == Some(false) {
                continue;
            }
            let (Some(udid), Some(name)) = (d.get("udid").and_then(|x| x.as_str()), d.get("name").and_then(|x| x.as_str())) else { continue };
            let state = match d.get("state").and_then(|x| x.as_str()).unwrap_or("") {
                "Booted" => State::On,
                "Booting" => State::Booting,
                _ => State::Off,
            };
            out.push((label.clone(), Device { platform: Platform::Ios, key: udid.into(), name: name.into(), detail: label.clone(), state, avd: None, serial: None }));
        }
    }
    out.sort_by(|a, b| {
        let (ra, rb) = (runtime_rank(&a.0), runtime_rank(&b.0));
        ra.0.cmp(&rb.0).then(rb.1.cmp(&ra.1)).then(a.1.name.cmp(&b.1.name))
    });
    Ok(out.into_iter().map(|x| x.1).collect())
}

/// Parse `emulator -list-avds` (skips the INFO/WARNING lines newer emulators print).
pub fn parse_avds(out: &str) -> Vec<String> {
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains(' ') && !l.starts_with("INFO") && !l.starts_with("WARNING") && !l.contains('|'))
        .map(String::from)
        .collect()
}

/// One line of `adb devices -l`: serial, state and the model name if given.
#[derive(Debug, PartialEq)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: Option<String>,
}

pub fn parse_adb_devices(out: &str) -> Vec<AdbDevice> {
    out.lines()
        .skip_while(|l| !l.starts_with("List of devices"))
        .skip(1)
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let serial = it.next()?.to_string();
            let state = it.next()?.to_string();
            let model = it.find_map(|kv| kv.strip_prefix("model:")).map(|m| m.replace('_', " "));
            Some(AdbDevice { serial, state, model })
        })
        .collect()
}

/// "Pixel_8_API_35" -> "Pixel 8 API 35"
pub fn avd_display(name: &str) -> String {
    name.replace('_', " ")
}

fn list_ios(tools: &Tools) -> Result<Vec<Device>, String> {
    let Some(xcrun) = &tools.xcrun else { return Ok(vec![]) };
    match tools.output(xcrun, &["simctl", "list", "devices", "available", "--json"]) {
        Ok(json) => parse_simctl(&json),
        Err(e) if e.contains("unable to find utility") || e.contains("xcode-select") => {
            Err("Xcode isn't set up. Install Xcode from the App Store, open it once, then run: sudo xcode-select -s /Applications/Xcode.app".into())
        }
        Err(e) => Err(e),
    }
}

fn list_android(tools: &Tools) -> Result<Vec<Device>, String> {
    let avds = match &tools.emulator {
        Some(e) => parse_avds(&tools.output(e, &["-list-avds"]).unwrap_or_default()),
        None => vec![],
    };
    let mut devices: Vec<Device> = avds
        .iter()
        .map(|a| Device { platform: Platform::Android, key: format!("avd:{a}"), name: avd_display(a), detail: "Android emulator".into(), state: State::Off, avd: Some(a.clone()), serial: None })
        .collect();
    let Some(adb) = &tools.adb else { return Ok(devices) };
    // If adb itself is broken, still list the emulators that can be started.
    let Ok(listed) = tools.output(adb, &["devices", "-l"]) else { return Ok(devices) };
    for d in parse_adb_devices(&listed) {
        let usable = d.state == "device";
        let booted = usable && tools.adb(&d.serial, &["shell", "getprop", "sys.boot_completed"]).map(|s| s.trim() == "1").unwrap_or(false);
        let state = if booted { State::On } else if usable || d.state == "offline" { State::Booting } else { State::Off };
        if d.serial.starts_with("emulator-") {
            let name = tools.adb(&d.serial, &["emu", "avd", "name"]).ok().and_then(|s| s.lines().next().map(|l| l.trim().to_string())).filter(|s| !s.is_empty());
            if let Some(dev) = name.as_ref().and_then(|n| devices.iter_mut().find(|x| x.avd.as_deref() == Some(n))) {
                dev.serial = Some(d.serial.clone());
                dev.state = state;
                continue;
            }
            devices.push(Device {
                platform: Platform::Android,
                key: d.serial.clone(),
                name: name.as_deref().map(avd_display).or(d.model.clone()).unwrap_or_else(|| d.serial.clone()),
                detail: "Android emulator".into(),
                state,
                avd: name,
                serial: Some(d.serial),
            });
        } else {
            let detail = if d.state == "unauthorized" { "USB device · allow debugging on the phone" } else { "USB device" };
            devices.push(Device { platform: Platform::Android, key: d.serial.clone(), name: d.model.clone().unwrap_or_else(|| d.serial.clone()), detail: detail.into(), state, avd: None, serial: Some(d.serial) });
        }
    }
    Ok(devices)
}

// ------------------------------------------------------------------ projects that can run on a device

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Xcode { container: PathBuf, schemes: Vec<String> },
    Gradle { module: String, app_id: Option<String> },
    Flutter,
    Expo { dev_client: bool },
    ReactNative,
    Capacitor,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub kind: Kind,
    /// Folder the build runs in.
    pub dir: PathBuf,
    pub label: String,
}

impl Target {
    pub fn supports(&self, p: Platform) -> bool {
        match self.kind {
            Kind::Xcode { .. } => p == Platform::Ios,
            Kind::Gradle { .. } => p == Platform::Android,
            _ => true,
        }
    }
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

const SKIP_DIRS: &[&str] = &["node_modules", "Pods", "build", "DerivedData", ".git", ".gradle", ".dart_tool", "target", "vendor", ".build"];

/// Folders to look for projects in: the root and two levels below it.
fn candidate_dirs(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf()];
    let mut level = vec![root.to_path_buf()];
    for _ in 0..2 {
        let mut next = vec![];
        for d in &level {
            let Ok(rd) = std::fs::read_dir(d) else { continue };
            let mut subs: Vec<PathBuf> = rd
                .flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    !n.starts_with('.') && !SKIP_DIRS.contains(&n) && !n.ends_with(".xcodeproj") && !n.ends_with(".xcworkspace") && !n.ends_with(".app")
                })
                .collect();
            subs.sort();
            next.extend(subs);
        }
        out.extend(next.iter().cloned());
        level = next;
    }
    out
}

fn xcode_schemes(container: &Path) -> Vec<String> {
    let mut schemes = vec![];
    let mut dirs = vec![container.join("xcshareddata/xcschemes")];
    // A workspace's schemes live in its projects; look next to it too.
    if container.extension().is_some_and(|e| e == "xcworkspace") {
        if let Some(parent) = container.parent() {
            for e in std::fs::read_dir(parent).into_iter().flatten().flatten() {
                if e.path().extension().is_some_and(|x| x == "xcodeproj") {
                    dirs.push(e.path().join("xcshareddata/xcschemes"));
                }
            }
        }
    }
    if let Ok(users) = std::fs::read_dir(container.join("xcuserdata")) {
        for u in users.flatten() {
            dirs.push(u.path().join("xcschemes"));
        }
    }
    for d in dirs {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "xcscheme") {
                if let Some(s) = p.file_stem().and_then(|s| s.to_str()) {
                    if !schemes.iter().any(|x| x == s) {
                        schemes.push(s.to_string());
                    }
                }
            }
        }
    }
    schemes.sort();
    // Xcode makes a scheme named after the project when none is shared; try that last.
    if let Some(stem) = container.file_stem().and_then(|s| s.to_str()) {
        if !schemes.iter().any(|x| x == stem) {
            schemes.push(stem.to_string());
        }
    }
    // Pods' schemes aren't apps.
    schemes.retain(|s| !s.starts_with("Pods-"));
    schemes
}

/// `applicationId "com.example.app"` / `applicationId = "…"` (falls back to `namespace`).
pub fn gradle_app_id(build_file: &str) -> Option<String> {
    let find = |key: &str| {
        let re = regex::Regex::new(&format!(r#"\b{key}\s*=?\s*\(?\s*["']([\w.]+)["']"#)).ok()?;
        re.captures(build_file).map(|c| c[1].to_string())
    };
    find("applicationId").or_else(|| find("namespace"))
}

fn is_android_app(build_file: &str) -> bool {
    build_file.contains("com.android.application") || build_file.contains("android.application") || build_file.contains("androidApplication")
}

/// Find the things in `root` that can be built and run on a phone, best guess first.
pub fn detect_targets(root: &Path) -> Vec<Target> {
    let mut out: Vec<Target> = vec![];
    let rel = |p: &Path| p.strip_prefix(root).ok().filter(|r| !r.as_os_str().is_empty()).map(|r| format!(" · {}", r.display())).unwrap_or_default();
    // Folders already claimed by a cross-platform project (their ios/ and android/ folders are
    // built by that project's own tool).
    let mut claimed: Vec<PathBuf> = vec![];
    let dirs = candidate_dirs(root);
    for d in &dirs {
        if claimed.iter().any(|c| d.starts_with(c)) {
            continue;
        }
        let pubspec = read(&d.join("pubspec.yaml"));
        if !pubspec.is_empty() && pubspec.contains("flutter:") && (d.join("ios").is_dir() || d.join("android").is_dir() || pubspec.contains("sdk: flutter")) {
            out.push(Target { kind: Kind::Flutter, dir: d.clone(), label: format!("Flutter{}", rel(d)) });
            claimed.push(d.clone());
            continue;
        }
        let pkg = read(&d.join("package.json"));
        if !pkg.is_empty() {
            let has = |dep: &str| pkg.contains(&format!("\"{dep}\""));
            let kind = if has("expo") {
                Some(Kind::Expo { dev_client: has("expo-dev-client") || d.join("ios").is_dir() || d.join("android").is_dir() })
            } else if has("react-native") {
                Some(Kind::ReactNative)
            } else if has("@capacitor/core") {
                Some(Kind::Capacitor)
            } else {
                None
            };
            if let Some(kind) = kind {
                let name = match kind {
                    Kind::Expo { .. } => "Expo",
                    Kind::ReactNative => "React Native",
                    _ => "Capacitor",
                };
                out.push(Target { kind, dir: d.clone(), label: format!("{name}{}", rel(d)) });
                claimed.push(d.clone());
                continue;
            }
        }
    }
    for d in &dirs {
        if claimed.iter().any(|c| d.starts_with(c)) {
            continue;
        }
        // Xcode: prefer the workspace (CocoaPods) over the project in the same folder.
        let entries: Vec<PathBuf> = std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).collect();
        let ws = entries.iter().find(|p| p.extension().is_some_and(|e| e == "xcworkspace"));
        let proj = entries.iter().find(|p| p.extension().is_some_and(|e| e == "xcodeproj"));
        if let Some(container) = ws.or(proj) {
            let name = container.file_stem().and_then(|s| s.to_str()).unwrap_or("App").to_string();
            out.push(Target { kind: Kind::Xcode { container: container.clone(), schemes: xcode_schemes(container) }, dir: d.clone(), label: format!("Xcode · {name}") });
        }
        // Gradle: a settings file here and an Android application module one level down.
        if d.join("settings.gradle").is_file() || d.join("settings.gradle.kts").is_file() {
            let mut modules: Vec<(String, String)> = vec![];
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let m = e.path();
                let build = [m.join("build.gradle.kts"), m.join("build.gradle")].iter().map(|p| read(p)).find(|s| !s.is_empty()).unwrap_or_default();
                if is_android_app(&build) {
                    modules.push((m.file_name().unwrap().to_string_lossy().into_owned(), build));
                }
            }
            modules.sort_by_key(|m| (m.0 != "app", m.0.clone()));
            for (module, build) in modules {
                out.push(Target { kind: Kind::Gradle { app_id: gradle_app_id(&build), module: module.clone() }, dir: d.clone(), label: format!("Gradle · {module}{}", rel(d)) });
            }
        }
    }
    out
}

/// Quote for /bin/sh.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// Where Xcode builds for a project go (outside the project, so nothing lands in the repo).
fn derived_data(container: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    container.hash(&mut h);
    let base = home().map(|h| h.join("Library/Caches/Polyglot/DerivedData")).unwrap_or_else(|| std::env::temp_dir().join("polyglot-derived-data"));
    base.join(format!("{}-{:x}", container.file_stem().and_then(|s| s.to_str()).unwrap_or("app"), h.finish()))
}

/// The shell script that builds `t` and starts it on `dev`. It expects the device to be
/// running already (see [`Devices::run`]) and gets its id in `$DEVICE`.
pub fn run_script(t: &Target, dev: &Device, scheme: Option<&str>, pid_file: &Path) -> String {
    let mut s = String::from("set -e\n");
    s.push_str(&format!("cd {}\n", sh_quote(&t.dir.to_string_lossy())));
    let ios = dev.platform == Platform::Ios;
    // Wait for the device to finish booting.
    if ios {
        s.push_str("echo \"› Waiting for the simulator…\"\nxcrun simctl bootstatus \"$DEVICE\" -b >/dev/null\n");
    } else {
        s.push_str(concat!(
            "echo \"› Waiting for the emulator…\"\n",
            "if [ -n \"$AVD\" ]; then\n",
            "  while [ -z \"$DEVICE\" ]; do\n",
            "    for s in $(adb devices | awk '/^emulator-/{print $1}'); do\n",
            "      [ \"$(adb -s \"$s\" emu avd name 2>/dev/null | head -n 1 | tr -d '\\r')\" = \"$AVD\" ] && DEVICE=$s\n",
            "    done\n",
            "    [ -n \"$DEVICE\" ] || sleep 2\n",
            "  done\n",
            "fi\n",
            "export ANDROID_SERIAL=\"$DEVICE\"\n",
            "adb wait-for-device\n",
            "until [ \"$(adb shell getprop sys.boot_completed 2>/dev/null | tr -d '\\r')\" = 1 ]; do sleep 2; done\n",
        ));
    }
    match &t.kind {
        Kind::Xcode { container, schemes } => {
            let scheme = scheme.map(String::from).or_else(|| schemes.first().cloned()).unwrap_or_else(|| "App".into());
            let flag = if container.extension().is_some_and(|e| e == "xcworkspace") { "-workspace" } else { "-project" };
            let dd = derived_data(container);
            s.push_str(&format!("SCHEME={}\nDD={}\n", sh_quote(&scheme), sh_quote(&dd.to_string_lossy())));
            s.push_str(&format!("echo \"› Building $SCHEME…\"\nxcodebuild {flag} {} -scheme \"$SCHEME\" -configuration Debug -destination \"id=$DEVICE\" -derivedDataPath \"$DD\" -quiet build\n", sh_quote(&container.to_string_lossy())));
            s.push_str(concat!(
                "PRODUCTS=\"$DD/Build/Products/Debug-iphonesimulator\"\n",
                "APP=\"$PRODUCTS/$SCHEME.app\"\n",
                "[ -d \"$APP\" ] || APP=$(ls -d \"$PRODUCTS\"/*.app 2>/dev/null | head -n 1)\n",
                "[ -d \"$APP\" ] || { echo \"Build finished but no .app was found in $PRODUCTS\"; exit 1; }\n",
                "BUNDLE=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' \"$APP/Info.plist\")\n",
                "echo \"› Installing $(basename \"$APP\")…\"\n",
                "xcrun simctl install \"$DEVICE\" \"$APP\"\n",
                "echo \"› Launching $BUNDLE (the app's output follows)\"\n",
                "exec xcrun simctl launch --console-pty --terminate-running-process \"$DEVICE\" \"$BUNDLE\"\n",
            ));
        }
        Kind::Gradle { module, app_id } => {
            let gradle = if t.dir.join("gradlew").is_file() { "sh ./gradlew" } else { "gradle" };
            s.push_str(&format!("echo \"› Building and installing :{module}…\"\n{gradle} :{module}:installDebug\n"));
            match app_id {
                Some(id) => {
                    s.push_str(&format!("APP={}\n", sh_quote(id)));
                    s.push_str(concat!(
                        "echo \"› Launching $APP (its log follows)\"\n",
                        "adb shell monkey -p \"$APP\" -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1 || true\n",
                        "sleep 1\n",
                        "PID=$(adb shell pidof -s \"$APP\" 2>/dev/null | tr -d '\\r' || true)\n",
                        "if [ -n \"$PID\" ]; then exec adb logcat -v brief --pid=\"$PID\"; else echo \"Installed. Open the app on the device.\"; fi\n",
                    ));
                }
                None => s.push_str("echo \"Installed. Open the app on the device.\"\n"),
            }
        }
        Kind::Flutter => {
            s.push_str(&format!("echo \"› flutter run (hot reload on save)\"\nexec flutter run -d \"$DEVICE\" --pid-file {}\n", sh_quote(&pid_file.to_string_lossy())));
        }
        Kind::Expo { dev_client } => {
            if *dev_client {
                let cmd = if ios { "npx expo run:ios --device \"$DEVICE\"" } else { "npx expo run:android --device \"${AVD:-$DEVICE}\"" };
                s.push_str(&format!("exec {cmd}\n"));
            } else {
                s.push_str(&format!("CI=1 exec npx expo start {}\n", if ios { "--ios" } else { "--android" }));
            }
        }
        Kind::ReactNative => {
            s.push_str(if ios { "exec npx react-native run-ios --udid \"$DEVICE\"\n" } else { "exec npx react-native run-android --deviceId \"$DEVICE\"\n" });
        }
        Kind::Capacitor => {
            s.push_str(if ios { "exec npx cap run ios --target \"$DEVICE\"\n" } else { "exec npx cap run android --target \"$DEVICE\"\n" });
        }
    }
    s
}

/// Remove terminal color codes and keep what the last carriage return left on the line.
pub fn clean_line(line: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07|\x1b[()][A-Z0-9]").unwrap());
    let line = line.trim_end_matches('\r');
    let line = line.rsplit('\r').next().unwrap_or(line);
    re.replace_all(line, "").into_owned()
}

/// Text for `adb shell input text`: spaces become %s, the rest is quoted for the device's shell.
/// Characters `input text` can't type (non-ASCII) are dropped.
pub fn adb_text_arg(text: &str) -> Option<String> {
    let t: String = text.chars().filter(|c| c.is_ascii() && !c.is_ascii_control()).collect();
    if t.is_empty() {
        return None;
    }
    let t = t.replace(' ', "%s");
    Some(format!("'{}'", t.replace('\'', r"'\''")))
}

// ------------------------------------------------------------------ background work

enum Msg {
    Listed { ios: Result<Vec<Device>, String>, android: Result<Vec<Device>, String> },
    Done { refresh: bool, err: Option<String> },
    Targets(PathBuf, Vec<Target>),
}

struct Frame {
    image: egui::ColorImage,
    /// Size of the device screen in its own pixels (what taps are measured in).
    native: [usize; 2],
    png: Vec<u8>,
}

/// Grabs the screen of one device again and again until `stop` is set.
struct Capture {
    key: String,
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<Result<Frame, String>>>>,
}

impl Capture {
    fn start(tools: Tools, dev: &Device, ctx: egui::Context) -> Option<Self> {
        let id = dev.target_id()?.to_string();
        let platform = dev.platform;
        let stop = Arc::new(AtomicBool::new(false));
        let latest: Arc<Mutex<Option<Result<Frame, String>>>> = Arc::default();
        let (st, lt) = (stop.clone(), latest.clone());
        std::thread::Builder::new()
            .name("device-screen".into())
            .spawn(move || {
                let tmp = std::env::temp_dir().join(format!("polyglot-sim-{}.png", std::process::id()));
                let mut fails = 0;
                while !st.load(Ordering::Relaxed) {
                    let t0 = Instant::now();
                    let png = match platform {
                        Platform::Ios => tools
                            .output(tools.xcrun.as_deref().unwrap_or(Path::new("xcrun")), &["simctl", "io", &id, "screenshot", "--type=png", &tmp.to_string_lossy()])
                            .and_then(|_| std::fs::read(&tmp).map_err(|e| e.to_string())),
                        Platform::Android => match &tools.adb {
                            Some(adb) => tools.cmd(adb).args(["-s", &id, "exec-out", "screencap", "-p"]).stderr(Stdio::null()).output().map_err(|e| e.to_string()).and_then(|o| {
                                if o.status.success() && o.stdout.starts_with(b"\x89PNG") { Ok(o.stdout) } else { Err("screencap failed".into()) }
                            }),
                            None => Err("adb was not found".into()),
                        },
                    };
                    let frame = png.and_then(|png| decode(png));
                    let failed = frame.is_err();
                    if failed {
                        fails += 1;
                    } else {
                        fails = 0;
                    }
                    // A booting device fails a few times; only report lasting trouble.
                    if !failed || fails >= 3 {
                        *lt.lock().unwrap() = Some(frame);
                        ctx.request_repaint();
                    }
                    let min = Duration::from_millis(if failed { 1500 } else { 250 });
                    let spent = t0.elapsed();
                    if spent < min {
                        std::thread::sleep(min - spent);
                    }
                }
                let _ = std::fs::remove_file(&tmp);
            })
            .ok()?;
        Some(Self { key: dev.key.clone(), stop, latest })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn decode(png: Vec<u8>) -> Result<Frame, String> {
    let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png).map_err(|e| e.to_string())?;
    let native = [img.width() as usize, img.height() as usize];
    // Enough pixels for a sharp picture on a Retina screen, without keeping a 4K texture.
    let img = if img.height() > 1400 || img.width() > 1400 { img.thumbnail(1400, 1400) } else { img };
    let rgba = img.to_rgba8();
    let image = egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw());
    Ok(Frame { image, native, png })
}

/// A build-and-run (or any long command) whose output streams into the panel's log.
struct Run {
    child: Child,
    lines: Receiver<String>,
    label: String,
    flutter_pid: Option<PathBuf>,
    started: Instant,
}

// ------------------------------------------------------------------ the panel

pub enum Action {
    Hide,
    Toast(String),
}

pub struct Devices {
    pub open: bool,
    platform: Platform,
    tools: Option<Tools>,
    ios: Vec<Device>,
    android: Vec<Device>,
    ios_err: Option<String>,
    android_err: Option<String>,
    listing: bool,
    listed_once: bool,
    last_list: Option<Instant>,
    selected: HashMap<Platform, String>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    jobs: Option<Sender<Job>>,
    pending: usize,
    capture: Option<Capture>,
    texture: Option<egui::TextureHandle>,
    native: [usize; 2],
    last_png: Option<Vec<u8>>,
    screen_err: Option<String>,
    paused: bool,
    drag_from: Option<egui::Pos2>,
    scroll_acc: f32,
    targets: Vec<Target>,
    targets_for: Option<PathBuf>,
    target: usize,
    scheme: HashMap<PathBuf, String>,
    run: Option<Run>,
    log: Vec<String>,
    show_log: bool,
    dark: HashMap<String, bool>,
}

/// A short command for the job thread (boot, shut down, tap…), run in order.
struct Job {
    program: PathBuf,
    args: Vec<String>,
    refresh: bool,
    detach: bool,
}

/// `adb -s SERIAL shell input text '…'`
fn is_text_input(j: &Job) -> bool {
    j.args.len() == 6 && j.args[2] == "shell" && j.args[3] == "input" && j.args[4] == "text" && j.args[5].starts_with('\'') && j.args[5].ends_with('\'')
}

impl Default for Devices {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self {
            open: false,
            platform: if cfg!(target_os = "macos") { Platform::Ios } else { Platform::Android },
            tools: None,
            ios: vec![],
            android: vec![],
            ios_err: None,
            android_err: None,
            listing: false,
            listed_once: false,
            last_list: None,
            selected: HashMap::new(),
            tx,
            rx,
            jobs: None,
            pending: 0,
            capture: None,
            texture: None,
            native: [0, 0],
            last_png: None,
            screen_err: None,
            paused: false,
            drag_from: None,
            scroll_acc: 0.0,
            targets: vec![],
            targets_for: None,
            target: 0,
            scheme: HashMap::new(),
            run: None,
            log: vec![],
            show_log: true,
            dark: HashMap::new(),
        }
    }
}

const MAX_LOG: usize = 4000;

impl Devices {
    fn tools(&mut self) -> Tools {
        self.tools.get_or_insert_with(find_tools).clone()
    }

    pub fn busy(&self) -> bool {
        self.run.is_some()
    }

    fn list(&self) -> &Vec<Device> {
        match self.platform {
            Platform::Ios => &self.ios,
            Platform::Android => &self.android,
        }
    }

    fn current(&self) -> Option<&Device> {
        let list = self.list();
        let key = self.selected.get(&self.platform);
        key.and_then(|k| list.iter().find(|d| &d.key == k))
            .or_else(|| list.iter().find(|d| d.state == State::On))
            .or_else(|| list.iter().find(|d| d.platform == Platform::Ios && d.name.starts_with("iPhone") && d.detail.starts_with("iOS")))
            .or_else(|| list.first())
    }

    fn refresh(&mut self) {
        if self.listing {
            return;
        }
        self.listing = true;
        self.last_list = Some(Instant::now());
        let tools = self.tools();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let (ios, android) = std::thread::scope(|s| {
                let i = s.spawn(|| list_ios(&tools));
                let a = list_android(&tools);
                (i.join().unwrap_or_else(|_| Err("simctl crashed".into())), a)
            });
            let _ = tx.send(Msg::Listed { ios, android });
        });
    }

    fn job(&mut self, program: PathBuf, args: &[&str], refresh: bool) {
        self.job_inner(program, args, refresh, false);
    }

    fn job_inner(&mut self, program: PathBuf, args: &[&str], refresh: bool, detach: bool) {
        let tools = self.tools();
        let sender = self.jobs.get_or_insert_with(|| {
            let (jtx, jrx) = channel::<Job>();
            let tx = self.tx.clone();
            std::thread::Builder::new()
                .name("device-jobs".into())
                .spawn(move || {
                    let mut next: Option<Job> = None;
                    while let Some(mut j) = next.take().or_else(|| jrx.recv().ok()) {
                        // Typing queues one `input text` per key; send what piled up as one.
                        while is_text_input(&j) {
                            match jrx.try_recv() {
                                Ok(k) if is_text_input(&k) && k.args[1] == j.args[1] => {
                                    let (a, b) = (j.args[5].clone(), k.args[5].clone());
                                    j.args[5] = format!("{}{}", &a[..a.len() - 1], &b[1..]);
                                    tx.send(Msg::Done { refresh: false, err: None }).ok();
                                }
                                Ok(k) => {
                                    next = Some(k);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        let err = if j.detach {
                            // Long-lived (an emulator): start it in its own process group so it
                            // outlives Polyglot and a Stop of a build, and reap it when it exits.
                            let mut c = tools.cmd(&j.program);
                            c.args(&j.args).stdout(Stdio::null()).stderr(Stdio::null());
                            #[cfg(unix)]
                            {
                                use std::os::unix::process::CommandExt;
                                c.process_group(0);
                            }
                            match c.spawn() {
                                Ok(mut ch) => {
                                    std::thread::spawn(move || ch.wait());
                                    None
                                }
                                Err(e) => Some(format!("{}: {e}", j.program.display())),
                            }
                        } else {
                            let a: Vec<&str> = j.args.iter().map(String::as_str).collect();
                            tools.output(&j.program, &a).err()
                        };
                        let _ = tx.send(Msg::Done { refresh: j.refresh, err });
                    }
                })
                .expect("thread");
            jtx
        });
        let _ = sender.send(Job { program, args: args.iter().map(|s| s.to_string()).collect(), refresh, detach });
        self.pending += 1;
    }

    fn boot(&mut self, dev: &Device) {
        let tools = self.tools();
        match dev.platform {
            Platform::Ios => {
                let Some(x) = tools.xcrun.clone() else { return };
                self.job(x, &["simctl", "boot", &dev.key], true);
                self.show_simulator_window(Some(&dev.key));
            }
            Platform::Android => {
                let (Some(e), Some(avd)) = (tools.emulator.clone(), dev.avd.clone()) else { return };
                self.job_inner(e, &["-avd", &avd], true, true);
                self.set_state(&dev.key, State::Booting);
            }
        }
    }

    fn shutdown(&mut self, dev: &Device) {
        let tools = self.tools();
        match dev.platform {
            Platform::Ios => {
                if let Some(x) = tools.xcrun.clone() {
                    self.job(x, &["simctl", "shutdown", &dev.key], true);
                }
            }
            Platform::Android => {
                if let (Some(adb), Some(s)) = (tools.adb.clone(), dev.serial.clone()) {
                    self.job(adb, &["-s", &s, "emu", "kill"], true);
                }
            }
        }
        self.capture = None;
        self.texture = None;
        self.set_state(&dev.key, State::Booting);
    }

    fn set_state(&mut self, key: &str, st: State) {
        for d in self.ios.iter_mut().chain(self.android.iter_mut()) {
            if d.key == key {
                d.state = st;
            }
        }
    }

    fn show_simulator_window(&mut self, udid: Option<&str>) {
        if cfg!(target_os = "macos") {
            let mut args = vec!["-a", "Simulator"];
            if let Some(u) = udid {
                args.extend(["--args", "-CurrentDeviceUDID", u]);
            }
            self.job(PathBuf::from("/usr/bin/open"), &args, false);
        }
    }

    fn adb_input(&mut self, serial: &str, args: &[&str]) {
        let Some(adb) = self.tools().adb else { return };
        let mut a = vec!["-s", serial, "shell", "input"];
        a.extend_from_slice(args);
        self.job(adb, &a, false);
    }

    fn toggle_appearance(&mut self, dev: &Device) {
        let dark = !self.dark.get(&dev.key).copied().unwrap_or(false);
        self.dark.insert(dev.key.clone(), dark);
        let tools = self.tools();
        match dev.platform {
            Platform::Ios => {
                if let Some(x) = tools.xcrun {
                    self.job(x, &["simctl", "ui", &dev.key, "appearance", if dark { "dark" } else { "light" }], false);
                }
            }
            Platform::Android => {
                if let (Some(adb), Some(s)) = (tools.adb, dev.serial.clone()) {
                    self.job(adb, &["-s", &s, "shell", "cmd", "uimode", "night", if dark { "yes" } else { "no" }], false);
                }
            }
        }
    }

    fn push_log(&mut self, line: String) {
        self.log.push(line);
        if self.log.len() > MAX_LOG {
            self.log.drain(..self.log.len() - MAX_LOG);
        }
    }

    /// Build the chosen project and start it on `dev`, booting the device first if needed.
    fn run(&mut self, t: &Target, dev: &Device) {
        self.stop_run();
        let tools = self.tools();
        if cfg!(windows) {
            self.push_log("Running projects from Polyglot needs macOS or Linux.".into());
            return;
        }
        if dev.state == State::Off {
            self.boot(dev);
        }
        let pid_file = std::env::temp_dir().join(format!("polyglot-flutter-{}.pid", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);
        let scheme = self.scheme.get(&t.dir).cloned();
        let script = run_script(t, dev, scheme.as_deref(), &pid_file);
        let mut cmd = tools.cmd(Path::new("/bin/sh"));
        cmd.arg("-c").arg(&script).current_dir(&t.dir).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.env("DEVICE", dev.target_id().unwrap_or(""));
        cmd.env("AVD", if dev.serial.is_none() { dev.avd.as_deref().unwrap_or("") } else { "" });
        cmd.env("TERM", "dumb").env("NO_COLOR", "1").env("FORCE_COLOR", "0");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        self.log.clear();
        self.show_log = true;
        let label = format!("{} on {}", t.label, dev.name);
        self.push_log(format!("› {label}"));
        match cmd.spawn() {
            Ok(mut child) => {
                let (ltx, lrx) = channel();
                if let Some(out) = child.stdout.take() {
                    stream_lines(out, ltx.clone());
                }
                if let Some(err) = child.stderr.take() {
                    stream_lines(err, ltx);
                }
                let flutter_pid = (t.kind == Kind::Flutter).then_some(pid_file);
                self.run = Some(Run { child, lines: lrx, label, flutter_pid, started: Instant::now() });
            }
            Err(e) => self.push_log(format!("Couldn't start the build: {e}")),
        }
    }

    pub fn stop_run(&mut self) {
        if let Some(mut r) = self.run.take() {
            let pid = r.child.id();
            // The whole process group (`--` so a negative pid isn't read as an option).
            #[cfg(unix)]
            {
                let _ = Command::new("kill").args(["-s", "TERM", "--", &format!("-{pid}")]).stderr(Stdio::null()).status();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3));
                    let _ = Command::new("kill").args(["-s", "KILL", "--", &format!("-{pid}")]).stderr(Stdio::null()).status();
                    let _ = r.child.wait();
                });
            }
            #[cfg(not(unix))]
            {
                let _ = r.child.kill();
                let _ = r.child.wait();
            }
            self.push_log("› Stopped".into());
        }
    }

    /// Flutter: hot reload (or restart) the running app.
    fn flutter_signal(&mut self, restart: bool) -> bool {
        let Some(pf) = self.run.as_ref().and_then(|r| r.flutter_pid.clone()) else { return false };
        let Some(pid) = std::fs::read_to_string(&pf).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else { return false };
        let sig = if restart { "-USR2" } else { "-USR1" };
        Command::new("kill").args([sig, &pid]).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
    }

    /// Called after a file is saved: hot reload a running Flutter app when Dart code changed.
    pub fn saved(&mut self, path: &Path) {
        if path.extension().is_some_and(|e| e == "dart") && self.flutter_signal(false) {
            self.push_log("› Hot reload".into());
        }
    }

    /// Work that has to happen every frame while the panel is open, or a build is running.
    pub fn poll(&mut self, ctx: &egui::Context, root: Option<&Path>) -> Vec<Action> {
        let mut actions = vec![];
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Listed { ios, android } => {
                    self.listing = false;
                    self.listed_once = true;
                    match ios {
                        Ok(v) => {
                            self.ios = v;
                            self.ios_err = None;
                        }
                        Err(e) => self.ios_err = Some(e),
                    }
                    match android {
                        Ok(v) => {
                            self.android = v;
                            self.android_err = None;
                        }
                        Err(e) => self.android_err = Some(e),
                    }
                }
                Msg::Done { refresh, err } => {
                    self.pending = self.pending.saturating_sub(1);
                    if let Some(e) = err {
                        actions.push(Action::Toast(e));
                    }
                    if refresh {
                        self.last_list = None;
                    }
                }
                Msg::Targets(root, t) => {
                    if self.targets_for.as_deref() == Some(&root) {
                        self.targets = t;
                        self.target = self.target.min(self.targets.len().saturating_sub(1));
                    }
                }
            }
        }
        // Build output
        let mut ended = None;
        if let Some(r) = &mut self.run {
            let mut new = vec![];
            while let Ok(l) = r.lines.try_recv() {
                new.push(l);
            }
            if let Ok(Some(st)) = r.child.try_wait() {
                // Let the reader threads finish first.
                std::thread::sleep(Duration::from_millis(20));
                while let Ok(l) = r.lines.try_recv() {
                    new.push(l);
                }
                ended = Some((st, r.label.clone(), r.started.elapsed()));
            }
            let any = !new.is_empty();
            for l in new {
                self.push_log(l);
            }
            if any {
                ctx.request_repaint();
            }
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        if let Some((st, label, took)) = ended {
            self.run = None;
            if st.success() {
                self.push_log(format!("› Finished in {:.0}s", took.as_secs_f32()));
            } else {
                self.push_log(format!("› Exited with {st}"));
                actions.push(Action::Toast(format!("{label} failed, see the Devices log")));
            }
        }
        if !self.open {
            self.capture = None;
            return actions;
        }
        // Device list: on opening, after actions, and every few seconds while open.
        if self.last_list.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
            self.refresh();
        }
        ctx.request_repaint_after(Duration::from_secs(5));
        // Projects in the open folder.
        if self.targets_for.as_deref() != root {
            self.targets_for = root.map(Path::to_path_buf);
            self.targets.clear();
            self.target = 0;
            if let Some(r) = root {
                let (r, tx, c) = (r.to_path_buf(), self.tx.clone(), ctx.clone());
                std::thread::spawn(move || {
                    // Opened a folder inside the project (Sources/, lib/…)? Look a little higher.
                    let home = home();
                    let t = r
                        .ancestors()
                        .take(3)
                        .take_while(|a| a.parent().is_some() && Some(*a) != home.as_deref())
                        .map(detect_targets)
                        .find(|t| !t.is_empty())
                        .unwrap_or_default();
                    let _ = tx.send(Msg::Targets(r, t));
                    c.request_repaint();
                });
            }
        }
        // Live screen of the selected device.
        let want = self.current().filter(|d| d.state != State::Off && d.target_id().is_some() && !self.paused).cloned();
        match (&want, &self.capture) {
            (Some(d), Some(c)) if c.key == d.key => {}
            (Some(d), _) => {
                self.capture = Capture::start(self.tools(), d, ctx.clone());
                self.texture = None;
                self.screen_err = None;
            }
            (None, Some(_)) => self.capture = None,
            (None, None) => {}
        }
        if let Some(c) = &self.capture {
            if let Some(f) = c.latest.lock().unwrap().take() {
                match f {
                    Ok(f) => {
                        self.native = f.native;
                        self.last_png = Some(f.png);
                        self.screen_err = None;
                        match &mut self.texture {
                            Some(t) => t.set(f.image, egui::TextureOptions::LINEAR),
                            None => self.texture = Some(ctx.load_texture("device-screen", f.image, egui::TextureOptions::LINEAR)),
                        }
                    }
                    Err(e) => self.screen_err = Some(e),
                }
            }
        }
        actions
    }

    pub fn ui(&mut self, ui: &mut Ui, accent: Color32) -> Vec<Action> {
        let mut actions = vec![];
        let weak = ui.visuals().text_color().gamma_multiply(0.6);
        // Header
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
            icons::paint(ui.painter(), r.shrink(2.0), Icon::Phone, accent);
            ui.label(RichText::new("Devices").size(14.0).strong());
            if self.listing || self.pending > 0 {
                ui.add(egui::Spinner::new().size(12.0));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                if icons::button(ui, Icon::Close, 26.0, false, "Hide").clicked() {
                    actions.push(Action::Hide);
                }
                if icons::button(ui, Icon::Refresh, 26.0, false, "Look for devices again").clicked() {
                    self.tools = None;
                    self.last_list = None;
                }
            });
        });
        ui.add_space(4.0);

        // iOS | Android
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let w = ((ui.available_width() - 4.0) / 2.0).floor();
            for p in [Platform::Ios, Platform::Android] {
                let n = match p {
                    Platform::Ios => self.ios.iter().filter(|d| d.state == State::On).count(),
                    Platform::Android => self.android.iter().filter(|d| d.state == State::On).count(),
                };
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::click());
                let on = self.platform == p;
                if on {
                    ui.painter().rect_filled(rect, 8.0, accent.gamma_multiply(0.18));
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 8.0, ui.visuals().widgets.hovered.weak_bg_fill);
                }
                let fg = if on { ui.visuals().strong_text_color() } else { weak };
                let label = if n > 0 { format!("{}  ·  {n} on", p.label()) } else { p.label().to_string() };
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, FontId::proportional(12.5), fg);
                if resp.clicked() {
                    self.platform = p;
                    self.drag_from = None;
                }
            }
        });
        ui.add_space(8.0);

        let tools = self.tools.clone().unwrap_or_default();
        let err = match self.platform {
            Platform::Ios => self.ios_err.clone(),
            Platform::Android => self.android_err.clone(),
        };
        if self.listed_once && self.list().is_empty() {
            setup_help(ui, self.platform, &tools, err.as_deref());
            ui.add_space(8.0);
            self.run_ui(ui, accent, None, &mut actions);
            return actions;
        }
        if let Some(e) = &err {
            ui.label(RichText::new(e).size(11.5).color(ui.visuals().warn_fg_color));
        }

        // Device picker + power button
        let cur = self.current().cloned();
        ui.horizontal(|ui| {
            let btn_w = 92.0;
            let combo_w = (ui.available_width() - btn_w - 8.0).max(80.0);
            let text = cur.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| if self.listed_once { "No devices".into() } else { "Looking for devices…".into() });
            let mut pick = None;
            egui::ComboBox::from_id_salt(("device-pick", self.platform))
                .selected_text(RichText::new(text).size(12.5))
                .width(combo_w)
                .height(420.0)
                .show_ui(ui, |ui| {
                    let mut last_group = String::new();
                    for d in self.list() {
                        if d.detail != last_group {
                            last_group = d.detail.clone();
                            ui.label(RichText::new(&d.detail).size(11.0).weak());
                        }
                        let dot = match d.state {
                            State::On => "●  ",
                            State::Booting => "◐  ",
                            State::Off => "○  ",
                        };
                        let sel = cur.as_ref().is_some_and(|c| c.key == d.key);
                        if ui.selectable_label(sel, format!("{dot}{}", d.name)).clicked() {
                            pick = Some(d.key.clone());
                        }
                    }
                });
            if let Some(k) = pick {
                self.selected.insert(self.platform, k);
                self.texture = None;
            }
            if let Some(d) = &cur {
                let (label, enabled) = match d.state {
                    State::Off => ("Boot", d.platform == Platform::Ios || d.avd.is_some()),
                    State::Booting => ("Starting…", false),
                    State::On => ("Shut down", d.platform == Platform::Ios || d.avd.is_some()),
                };
                let b = if d.state == State::Off { egui::Button::new(RichText::new(label).color(Color32::WHITE)).fill(accent) } else { egui::Button::new(label) };
                if ui.add_enabled(enabled, b.min_size(Vec2::new(btn_w, 24.0)).corner_radius(8.0)).clicked() {
                    if d.state == State::Off { self.boot(d) } else { self.shutdown(d) }
                }
            }
        });
        if let Some(d) = &cur {
            ui.label(RichText::new(&d.detail).size(11.0).color(weak));
        }
        ui.add_space(6.0);

        // Room for the run controls and log below the screen.
        let below = if self.show_log && !self.log.is_empty() { 230.0 } else { 96.0 };
        let screen_h = (ui.available_height() - below).max(160.0);
        self.screen_ui(ui, accent, cur.as_ref(), screen_h);
        ui.add_space(6.0);
        self.run_ui(ui, accent, cur.as_ref(), &mut actions);
        actions
    }

    fn screen_ui(&mut self, ui: &mut Ui, accent: Color32, cur: Option<&Device>, h: f32) {
        let w = ui.available_width();
        let (area, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
        let weak = ui.visuals().text_color().gamma_multiply(0.55);
        let bezel = ui.visuals().extreme_bg_color;
        let Some(dev) = cur else { return };
        // The phone: a rounded frame around the picture, sized to the screen's shape.
        let aspect = if self.native[0] > 0 && self.texture.is_some() { self.native[0] as f32 / self.native[1] as f32 } else { 0.46 };
        let toolbar = 30.0;
        let avail = egui::Rect::from_min_max(area.min, area.max - Vec2::new(0.0, toolbar));
        let mut sh = avail.height() - 16.0;
        let mut sw = sh * aspect;
        if sw > avail.width() - 16.0 {
            sw = avail.width() - 16.0;
            sh = sw / aspect;
        }
        let screen = egui::Rect::from_center_size(avail.center(), Vec2::new(sw, sh));
        let radius = (sw.min(sh) * 0.09).clamp(6.0, 36.0);
        let frame = screen.expand(7.0);
        ui.painter().rect_filled(frame, radius + 7.0, bezel);
        ui.painter().rect_stroke(frame, radius + 7.0, egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color), egui::StrokeKind::Inside);
        let id = ui.scope_id().with(("device-screen", &dev.key));
        let resp = ui.interact(screen, id, Sense::click_and_drag());
        match (&self.texture, dev.state) {
            (Some(tex), _) => {
                // The picture with the phone's rounded corners.
                let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                ui.painter().add(egui::epaint::RectShape::filled(screen, radius, Color32::WHITE).with_texture(tex.id(), uv));
            }
            (None, st) => {
                ui.painter().rect_filled(screen, radius, Color32::from_gray(12));
                let msg = match st {
                    State::Off => "Boot the device to see its screen",
                    _ if self.paused => "Screen paused",
                    _ => self.screen_err.as_deref().unwrap_or("Starting…"),
                };
                ui.painter().text(screen.center(), egui::Align2::CENTER_CENTER, msg, FontId::proportional(12.0), Color32::from_gray(170));
                if st == State::Off && resp.clicked() {
                    self.boot(dev);
                }
            }
        }
        if dev.state == State::On && self.texture.is_some() {
            let native = self.native;
            let to_device = move |p: egui::Pos2| -> (i32, i32) {
                let x = ((p.x - screen.left()) / screen.width()).clamp(0.0, 1.0) * native[0] as f32;
                let y = ((p.y - screen.top()) / screen.height()).clamp(0.0, 1.0) * native[1] as f32;
                (x.round() as i32, y.round() as i32)
            };
            match dev.platform {
                Platform::Android => {
                    let serial = dev.serial.clone().unwrap_or_default();
                    resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
                    if resp.drag_started() {
                        self.drag_from = resp.interact_pointer_pos();
                    }
                    if resp.drag_stopped() {
                        if let (Some(a), Some(b)) = (self.drag_from.take(), ui.ctx().input(|i| i.pointer.interact_pos())) {
                            let (x0, y0) = to_device(a);
                            let (x1, y1) = to_device(b);
                            let ms = 250.max(((x1 - x0).abs() + (y1 - y0).abs()) as i64 / 4).min(800);
                            self.adb_input(&serial, &["swipe", &x0.to_string(), &y0.to_string(), &x1.to_string(), &y1.to_string(), &ms.to_string()]);
                        }
                    }
                    if resp.clicked() {
                        if let Some(p) = resp.interact_pointer_pos() {
                            let (x, y) = to_device(p);
                            self.adb_input(&serial, &["tap", &x.to_string(), &y.to_string()]);
                        }
                        resp.request_focus();
                    }
                    // Scrolling over the screen becomes a swipe.
                    if resp.hovered() {
                        let dy = ui.ctx().input(|i| i.smooth_scroll_delta.y);
                        if dy != 0.0 {
                            ui.ctx().input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
                            self.scroll_acc += dy;
                        }
                        if self.scroll_acc.abs() > 40.0 && self.pending < 2 {
                            let c = screen.center();
                            let (x, y0) = to_device(c);
                            let dist = (self.scroll_acc / screen.height() * self.native[1] as f32 * 1.5) as i32;
                            let y1 = (y0 + dist).clamp(1, self.native[1] as i32 - 1);
                            self.adb_input(&serial, &["swipe", &x.to_string(), &y0.to_string(), &x.to_string(), &y1.to_string(), "120"]);
                            self.scroll_acc = 0.0;
                        }
                    }
                    // Typing goes to the device while its screen has focus.
                    if resp.has_focus() {
                        ui.memory_mut(|m| m.set_focus_lock_filter(id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: false }));
                        let events = ui.ctx().input(|i| i.events.clone());
                        let mut text = String::new();
                        for ev in events {
                            match ev {
                                egui::Event::Text(t) => text.push_str(&t),
                                egui::Event::Key { key, pressed: true, modifiers, .. } if !modifiers.command => {
                                    let code = match key {
                                        egui::Key::Enter => Some("66"),
                                        egui::Key::Backspace => Some("67"),
                                        egui::Key::Delete => Some("112"),
                                        egui::Key::Tab => Some("61"),
                                        egui::Key::ArrowUp => Some("19"),
                                        egui::Key::ArrowDown => Some("20"),
                                        egui::Key::ArrowLeft => Some("21"),
                                        egui::Key::ArrowRight => Some("22"),
                                        egui::Key::Escape => Some("4"),
                                        _ => None,
                                    };
                                    if let Some(c) = code {
                                        if !text.is_empty() {
                                            if let Some(a) = adb_text_arg(&std::mem::take(&mut text)) {
                                                self.adb_input(&serial, &["text", &a]);
                                            }
                                        }
                                        self.adb_input(&serial, &["keyevent", c]);
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let Some(a) = adb_text_arg(&text) {
                            self.adb_input(&serial, &["text", &a]);
                        }
                        ui.painter().rect_stroke(frame, radius + 7.0, egui::Stroke::new(1.5, accent.gamma_multiply(0.8)), egui::StrokeKind::Inside);
                    }
                    resp.on_hover_text("Click to tap, drag to swipe, scroll to scroll. Type while it's selected.");
                }
                Platform::Ios => {
                    if resp.clicked() {
                        self.show_simulator_window(Some(&dev.key));
                    }
                    resp.on_hover_text("Click to use it in the Simulator window (iOS doesn't take clicks from other apps)");
                }
            }
        }

        // Toolbar under the phone
        let bar = egui::Rect::from_min_max(egui::pos2(area.left(), area.bottom() - toolbar), area.max);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bar).layout(egui::Layout::left_to_right(egui::Align::Center)));
        let ui = &mut child;
        ui.spacing_mut().item_spacing.x = 4.0;
        let on = dev.state == State::On;
        if dev.platform == Platform::Android && dev.serial.is_some() {
            let serial = dev.serial.clone().unwrap();
            for (icon, tip, code) in [(Icon::Back, "Back", "4"), (Icon::Home, "Home", "3"), (Icon::Recents, "Recent apps", "187")] {
                if ui.add_enabled_ui(on, |ui| icons::button(ui, icon, 26.0, false, tip)).inner.clicked() {
                    self.adb_input(&serial, &["keyevent", code]);
                }
            }
        }
        if dev.platform == Platform::Ios && icons::button(ui, Icon::Phone, 26.0, false, "Show the Simulator window").clicked() {
            self.show_simulator_window(Some(&dev.key));
        }
        if ui.add_enabled_ui(on, |ui| icons::button(ui, Icon::Moon, 26.0, self.dark.get(&dev.key).copied().unwrap_or(false), "Switch light / dark mode")).inner.clicked() {
            self.toggle_appearance(dev);
        }
        if ui.add_enabled_ui(self.last_png.is_some() && on, |ui| icons::button(ui, Icon::Camera, 26.0, false, "Save a screenshot…")).inner.clicked() {
            if let Some(png) = &self.last_png {
                let name = format!("{} screenshot.png", dev.name);
                if let Some(p) = rfd::FileDialog::new().set_file_name(&name).add_filter("PNG", &["png"]).save_file() {
                    let _ = std::fs::write(p, png);
                }
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if on {
                let tip = if self.paused { "Show the live screen" } else { "Pause the live screen (saves a little CPU)" };
                if ui.add(egui::Button::new(RichText::new(if self.paused { "Resume" } else { "Pause" }).size(11.5)).small().frame(false)).on_hover_text(tip).clicked() {
                    self.paused = !self.paused;
                    if self.paused {
                        self.capture = None;
                    }
                }
                if self.native[0] > 0 {
                    ui.label(RichText::new(format!("{}×{}", self.native[0], self.native[1])).size(10.5).color(weak));
                }
            }
        });
    }

    fn run_ui(&mut self, ui: &mut Ui, accent: Color32, cur: Option<&Device>, actions: &mut Vec<Action>) {
        let _ = actions;
        let weak = ui.visuals().text_color().gamma_multiply(0.6);
        let usable: Vec<usize> = self.targets.iter().enumerate().filter(|(_, t)| t.supports(self.platform)).map(|(i, _)| i).collect();
        if !usable.contains(&self.target) {
            if let Some(&f) = usable.first() {
                self.target = f;
            }
        }
        let running = self.run.is_some();
        egui::Frame::new().fill(ui.visuals().extreme_bg_color.gamma_multiply(0.6)).corner_radius(10.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if self.targets_for.is_none() {
                ui.label(RichText::new("Open a project folder to build and run it here.").size(12.0).color(weak));
            } else if usable.is_empty() && !running {
                let what = match self.platform {
                    Platform::Ios => "No iOS project found in this folder (Xcode, Flutter, React Native, Expo or Capacitor).",
                    Platform::Android => "No Android project found in this folder (Gradle, Flutter, React Native, Expo or Capacitor).",
                };
                ui.label(RichText::new(what).size(12.0).color(weak));
            } else {
                ui.horizontal(|ui| {
                    let btn_w = 72.0;
                    let t = self.targets.get(self.target).cloned();
                    let has_schemes = matches!(&t, Some(Target { kind: Kind::Xcode { schemes, .. }, .. }) if schemes.len() > 1);
                    let combo_w = (ui.available_width() - btn_w - 8.0 - if has_schemes { 110.0 } else { 0.0 }).max(80.0);
                    egui::ComboBox::from_id_salt("run-target")
                        .selected_text(RichText::new(t.as_ref().map(|t| t.label.as_str()).unwrap_or("")).size(12.0))
                        .width(combo_w)
                        .show_ui(ui, |ui| {
                            for &i in &usable {
                                ui.selectable_value(&mut self.target, i, &self.targets[i].label);
                            }
                        });
                    if let Some(Target { kind: Kind::Xcode { schemes, .. }, dir, .. }) = &t {
                        if schemes.len() > 1 {
                            let cur = self.scheme.get(dir).cloned().unwrap_or_else(|| schemes[0].clone());
                            let mut pick = cur.clone();
                            egui::ComboBox::from_id_salt("run-scheme").selected_text(RichText::new(&cur).size(12.0)).width(102.0).show_ui(ui, |ui| {
                                for s in schemes {
                                    ui.selectable_value(&mut pick, s.clone(), s);
                                }
                            });
                            if pick != cur {
                                self.scheme.insert(dir.clone(), pick);
                            }
                        }
                    }
                    if running {
                        if ui.add(egui::Button::new("Stop").min_size(Vec2::new(btn_w, 24.0)).corner_radius(8.0)).clicked() {
                            self.stop_run();
                        }
                    } else {
                        let can = cur.is_some_and(|d| d.target_id().is_some() || d.avd.is_some()) && t.is_some();
                        let b = egui::Button::new(RichText::new("Run").color(Color32::WHITE)).fill(accent).min_size(Vec2::new(btn_w, 24.0)).corner_radius(8.0);
                        if ui.add_enabled(can, b).on_hover_text("Build the project and start it on this device").clicked() {
                            if let (Some(t), Some(d)) = (t, cur) {
                                self.run(&t, d);
                            }
                        }
                    }
                });
                if running {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(11.0));
                        let label = self.run.as_ref().map(|r| r.label.clone()).unwrap_or_default();
                        ui.add(egui::Label::new(RichText::new(label).size(11.5).color(weak)).truncate());
                        if self.run.as_ref().is_some_and(|r| r.flutter_pid.is_some()) {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("Restart").on_hover_text("Hot restart").clicked() && self.flutter_signal(true) {
                                    self.push_log("› Hot restart".into());
                                }
                                if ui.small_button("Reload").on_hover_text("Hot reload (also happens when you save a .dart file)").clicked() && self.flutter_signal(false) {
                                    self.push_log("› Hot reload".into());
                                }
                            });
                        }
                    });
                }
            }
            if !self.log.is_empty() {
                ui.horizontal(|ui| {
                    let (ir, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                    icons::paint(ui.painter(), ir, if self.show_log { Icon::ChevronDown } else { Icon::ChevronRight }, weak);
                    let r = ui.add(egui::Label::new(RichText::new("Output").size(11.5).color(weak)).sense(Sense::click()));
                    if r.clicked() {
                        self.show_log = !self.show_log;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::small(ui, Icon::Clear, "Clear output").clicked() {
                            self.log.clear();
                        }
                    });
                });
                if self.show_log && !self.log.is_empty() {
                    let row_h = 15.0;
                    let font = FontId::monospace(11.0);
                    let err_color = ui.visuals().error_fg_color;
                    let text_color = ui.visuals().text_color();
                    ScrollArea::both().id_salt("device-log").max_height(ui.available_height().max(60.0)).auto_shrink([false, true]).stick_to_bottom(true).show_rows(ui, row_h, self.log.len(), |ui, range| {
                        for l in &self.log[range] {
                            let lower = l.to_lowercase();
                            let color = if l.starts_with('›') {
                                accent
                            } else if lower.contains("error") || lower.contains("failed") || lower.starts_with("e/") {
                                err_color
                            } else {
                                text_color
                            };
                            ui.add(egui::Label::new(RichText::new(l).font(font.clone()).color(color)).extend());
                        }
                    });
                }
            }
        });
    }
}

impl Drop for Devices {
    /// Don't leave a build or `flutter run` going after Polyglot quits (booted devices stay up).
    fn drop(&mut self) {
        self.stop_run();
    }
}

fn stream_lines<R: Read + Send + 'static>(r: R, tx: Sender<String>) {
    std::thread::spawn(move || {
        let mut rd = BufReader::new(r);
        let mut buf = vec![];
        loop {
            buf.clear();
            match rd.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let l = clean_line(String::from_utf8_lossy(&buf).trim_end_matches('\n'));
                    if tx.send(l).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn setup_help(ui: &mut Ui, p: Platform, tools: &Tools, err: Option<&str>) {
    let weak = ui.visuals().text_color().gamma_multiply(0.65);
    egui::Frame::new().fill(ui.visuals().extreme_bg_color.gamma_multiply(0.6)).corner_radius(10.0).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        match p {
            Platform::Ios => {
                if !cfg!(target_os = "macos") && tools.xcrun.is_none() {
                    ui.label(RichText::new("The iOS Simulator only runs on a Mac").strong());
                    ui.label(RichText::new("It comes with Xcode, which is macOS only.").size(12.0).color(weak));
                    return;
                }
                ui.label(RichText::new("No iOS simulators yet").strong());
                ui.add_space(4.0);
                for step in [
                    "1. Install Xcode from the App Store and open it once.",
                    "2. In Xcode › Settings › Components, download an iOS simulator.",
                    "3. Click the refresh button above.",
                ] {
                    ui.label(RichText::new(step).size(12.0));
                }
            }
            Platform::Android => {
                ui.label(RichText::new(if tools.emulator.is_none() && tools.adb.is_none() { "Android SDK not found" } else { "No Android emulators yet" }).strong());
                ui.add_space(4.0);
                for step in [
                    "1. Install Android Studio and finish its setup wizard (it installs the SDK and emulator).",
                    "2. In Android Studio › Device Manager, create a virtual device.",
                    "3. Click the refresh button above. Phones plugged in with USB debugging on show up too.",
                ] {
                    ui.label(RichText::new(step).size(12.0));
                }
                if tools.sdk.is_none() {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Polyglot looks in $ANDROID_HOME and ~/Library/Android/sdk.").size(11.0).color(weak));
                }
            }
        }
        if let Some(e) = err {
            ui.add_space(6.0);
            ui.label(RichText::new(e).size(11.5).color(ui.visuals().warn_fg_color));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMCTL: &str = r#"{
      "devices" : {
        "com.apple.CoreSimulator.SimRuntime.iOS-17-5" : [
          { "state" : "Shutdown", "isAvailable" : true, "name" : "iPhone 15", "udid" : "AAA" }
        ],
        "com.apple.CoreSimulator.SimRuntime.iOS-18-2" : [
          { "state" : "Booted", "isAvailable" : true, "name" : "iPhone 16 Pro", "udid" : "BBB" },
          { "state" : "Shutdown", "isAvailable" : false, "name" : "Broken", "udid" : "CCC" },
          { "state" : "Shutdown", "isAvailable" : true, "name" : "iPad Air", "udid" : "DDD" }
        ],
        "com.apple.CoreSimulator.SimRuntime.watchOS-11-2" : [
          { "state" : "Shutdown", "isAvailable" : true, "name" : "Apple Watch Ultra 2", "udid" : "EEE" }
        ],
        "com.apple.CoreSimulator.SimRuntime.xrOS-2-2" : []
      }
    }"#;

    #[test]
    fn simctl_list() {
        let d = parse_simctl(SIMCTL).unwrap();
        let names: Vec<&str> = d.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["iPad Air", "iPhone 16 Pro", "iPhone 15", "Apple Watch Ultra 2"]);
        assert_eq!(d[1].state, State::On);
        assert_eq!(d[1].detail, "iOS 18.2");
        assert_eq!(d[1].target_id(), Some("BBB"));
        assert_eq!(runtime_label("com.apple.CoreSimulator.SimRuntime.xrOS-2-2"), "visionOS 2.2");
        assert!(parse_simctl("nope").is_err());
    }

    #[test]
    fn adb_and_avds() {
        let out = "* daemon not running; starting now at tcp:5037\n* daemon started successfully\nList of devices attached\nemulator-5554          device product:sdk_gphone64_arm64 model:sdk_gphone64_arm64 device:emu64a transport_id:1\nR58M12ABC              unauthorized usb:1-1 transport_id:2\nemulator-5556 offline\n\n";
        let d = parse_adb_devices(out);
        assert_eq!(d.len(), 3);
        assert_eq!(d[0], AdbDevice { serial: "emulator-5554".into(), state: "device".into(), model: Some("sdk gphone64 arm64".into()) });
        assert_eq!(d[1].state, "unauthorized");
        assert_eq!(d[2].model, None);
        let avds = parse_avds("INFO    | Storing crashdata in: /tmp/x\nPixel_8_API_35\nMedium_Phone\n");
        assert_eq!(avds, ["Pixel_8_API_35", "Medium_Phone"]);
        assert_eq!(avd_display("Pixel_8_API_35"), "Pixel 8 API 35");
    }

    #[test]
    fn app_id() {
        assert_eq!(gradle_app_id("android {\n    namespace = \"com.ex.ns\"\n    defaultConfig {\n        applicationId = \"com.ex.app\"\n    }\n}").as_deref(), Some("com.ex.app"));
        assert_eq!(gradle_app_id("android {\n  defaultConfig {\n    applicationId 'org.groovy.app'\n  }\n}").as_deref(), Some("org.groovy.app"));
        assert_eq!(gradle_app_id("android {\n    namespace \"com.only.ns\"\n}").as_deref(), Some("com.only.ns"));
        assert_eq!(gradle_app_id("// nothing"), None);
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("polyglot-devices-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn detects_projects() {
        let root = tmp("detect");
        // A native Android app
        std::fs::create_dir_all(root.join("android-app/app")).unwrap();
        std::fs::write(root.join("android-app/settings.gradle.kts"), "include(\":app\")").unwrap();
        std::fs::write(root.join("android-app/gradlew"), "#!/bin/sh").unwrap();
        std::fs::write(root.join("android-app/app/build.gradle.kts"), "plugins { id(\"com.android.application\") }\nandroid { defaultConfig { applicationId = \"com.ex.app\" } }").unwrap();
        // A native iOS app with two shared schemes
        std::fs::create_dir_all(root.join("ios-app/Demo.xcodeproj/xcshareddata/xcschemes")).unwrap();
        std::fs::write(root.join("ios-app/Demo.xcodeproj/xcshareddata/xcschemes/Demo.xcscheme"), "").unwrap();
        std::fs::write(root.join("ios-app/Demo.xcodeproj/xcshareddata/xcschemes/Widgets.xcscheme"), "").unwrap();
        // A Flutter app whose ios/ and android/ folders must not show up on their own
        std::fs::create_dir_all(root.join("flutter_app/ios/Runner.xcworkspace")).unwrap();
        std::fs::create_dir_all(root.join("flutter_app/android/app")).unwrap();
        std::fs::write(root.join("flutter_app/pubspec.yaml"), "name: x\ndependencies:\n  flutter:\n    sdk: flutter\n").unwrap();
        std::fs::write(root.join("flutter_app/android/settings.gradle"), "").unwrap();
        std::fs::write(root.join("flutter_app/android/app/build.gradle"), "apply plugin: 'com.android.application'").unwrap();
        // node_modules is ignored
        std::fs::create_dir_all(root.join("node_modules/x/ios/X.xcodeproj")).unwrap();

        let t = detect_targets(&root);
        let labels: Vec<&str> = t.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["Flutter · flutter_app", "Gradle · app · android-app", "Xcode · Demo"], "{t:#?}");
        match &t[2].kind {
            Kind::Xcode { schemes, .. } => assert_eq!(schemes, &["Demo", "Widgets"]),
            k => panic!("{k:?}"),
        }
        assert_eq!(t[1].kind, Kind::Gradle { module: "app".into(), app_id: Some("com.ex.app".into()) });
        assert!(t[2].supports(Platform::Ios) && !t[2].supports(Platform::Android));
        assert!(t[0].supports(Platform::Ios) && t[0].supports(Platform::Android));

        // Expo at the root claims everything below it.
        let root2 = tmp("expo");
        std::fs::create_dir_all(root2.join("ios/App.xcworkspace")).unwrap();
        std::fs::write(root2.join("package.json"), r#"{"dependencies":{"expo":"~52.0.0","react-native":"0.76.0"}}"#).unwrap();
        let t = detect_targets(&root2);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].kind, Kind::Expo { dev_client: true });
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(root2);
    }

    #[test]
    fn scripts_are_valid_shell() {
        let ios = Device { platform: Platform::Ios, key: "UDID-1".into(), name: "iPhone 16".into(), detail: "iOS 18.2".into(), state: State::On, avd: None, serial: None };
        let android = Device { platform: Platform::Android, key: "avd:Pixel".into(), name: "Pixel".into(), detail: String::new(), state: State::Off, avd: Some("Pixel".into()), serial: None };
        let dir = PathBuf::from("/tmp/it's a project");
        let targets = [
            Target { kind: Kind::Xcode { container: dir.join("App.xcworkspace"), schemes: vec!["App".into()] }, dir: dir.clone(), label: String::new() },
            Target { kind: Kind::Gradle { module: "app".into(), app_id: Some("com.ex".into()) }, dir: dir.clone(), label: String::new() },
            Target { kind: Kind::Gradle { module: "app".into(), app_id: None }, dir: dir.clone(), label: String::new() },
            Target { kind: Kind::Flutter, dir: dir.clone(), label: String::new() },
            Target { kind: Kind::Expo { dev_client: false }, dir: dir.clone(), label: String::new() },
            Target { kind: Kind::Expo { dev_client: true }, dir: dir.clone(), label: String::new() },
            Target { kind: Kind::ReactNative, dir: dir.clone(), label: String::new() },
            Target { kind: Kind::Capacitor, dir: dir.clone(), label: String::new() },
        ];
        for t in &targets {
            for d in [&ios, &android] {
                if !t.supports(d.platform) {
                    continue;
                }
                let s = run_script(t, d, None, Path::new("/tmp/pid file"));
                let ok = Command::new("sh").args(["-n", "-c", &s]).status().unwrap().success();
                assert!(ok, "bad script for {:?} on {:?}:\n{s}", t.kind, d.platform);
                assert!(s.contains("cd '/tmp/it'\\''s a project'"), "{s}");
            }
        }
        assert_eq!(sh_quote("abc-1.2"), "abc-1.2");
        assert_eq!(sh_quote("a b"), "'a b'");
    }

    #[test]
    fn cleans_output() {
        assert_eq!(clean_line("\x1b[1m\x1b[32mBUILD SUCCESSFUL\x1b[0m in 3s"), "BUILD SUCCESSFUL in 3s");
        assert_eq!(clean_line("50%\r75%\r100% done\r"), "100% done");
        assert_eq!(adb_text_arg("hi there").as_deref(), Some("'hi%sthere'"));
        assert_eq!(adb_text_arg("it's").as_deref(), Some(r"'it'\''s'"));
        assert_eq!(adb_text_arg("é"), None);
    }
}
