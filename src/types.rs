//! Plain data shared by every layer: sampling, classification, aggregation and UI.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

pub type Pid = u32;

/// Static facts about one GPU, read once at startup.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DeviceInfo {
    pub index: u32,
    pub name: String,
    pub uuid: String,
    pub driver_version: String,
    pub memory_total: u64,
    pub power_limit_w: Option<f32>,
    pub max_sm_clock_mhz: Option<u32>,
    pub max_mem_clock_mhz: Option<u32>,
    pub slowdown_temp_c: Option<u32>,
    pub pcie_max_gen: Option<u32>,
    pub pcie_max_width: Option<u32>,
}

/// Why the GPU is currently running slower than it could.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Throttle {
    pub idle: bool,
    pub power: bool,
    pub thermal: bool,
    pub hardware: bool,
    pub unknown: bool,
}

impl Throttle {
    /// True when something other than being idle is holding clocks down.
    pub fn is_limited(&self) -> bool {
        self.power || self.thermal || self.hardware
    }
}

/// Device-wide readings from one sampling tick. Optional fields are sensors the GPU does not expose.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DeviceSample {
    pub gpu_util: u8,
    pub mem_ctrl_util: u8,
    pub mem_used: u64,
    pub mem_total: u64,
    pub power_w: Option<f32>,
    pub power_limit_w: Option<f32>,
    pub temp_c: Option<u32>,
    pub fan_pct: Option<u32>,
    pub sm_clock_mhz: Option<u32>,
    pub mem_clock_mhz: Option<u32>,
    pub enc_util: Option<u8>,
    pub dec_util: Option<u8>,
    pub pcie_tx_kbps: Option<u32>,
    pub pcie_rx_kbps: Option<u32>,
    pub throttle: Throttle,
    pub per_process_unsupported: bool,
}

impl DeviceSample {
    pub fn mem_free(&self) -> u64 {
        self.mem_total.saturating_sub(self.mem_used)
    }
}

/// Which kind of GPU context a process holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ContextKind {
    Compute,
    Graphics,
    Both,
}

/// Per-process busy percentages over the last sampling window. Zero means "no activity seen".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct EngineUtil {
    pub sm: u8,
    pub mem: u8,
    pub enc: u8,
    pub dec: u8,
}

/// One process holding a context on one GPU.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GpuProcess {
    pub pid: Pid,
    pub device: usize,
    pub kind: ContextKind,
    pub mem_bytes: Option<u64>,
    pub util: EngineUtil,
}

/// Everything one backend poll returns. `processes` spans all devices; `GpuProcess::device` is the position in `devices`.
#[derive(Clone, Debug)]
pub struct RawSample {
    pub devices: Vec<DeviceSample>,
    pub processes: Vec<GpuProcess>,
}

/// Container runtimes recognised from a process's cgroup path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum ContainerRuntime {
    Docker,
    Podman,
    Containerd,
    Lxc,
    Flatpak,
    Snap,
}

impl ContainerRuntime {
    pub fn label(self) -> &'static str {
        match self {
            Self::Docker => "Docker",
            Self::Podman => "Podman",
            Self::Containerd => "containerd",
            Self::Lxc => "LXC",
            Self::Flatpak => "Flatpak",
            Self::Snap => "Snap",
        }
    }
}

/// The container a process runs in, with the runtime's own identifier (full id, or app id for Flatpak and Snap).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct Container {
    pub runtime: ContainerRuntime,
    pub id: String,
}

impl Container {
    /// Twelve-character id prefix as shown by `docker ps`, or the whole id when it is an app name.
    pub fn short_id(&self) -> &str {
        let is_hex = self.id.len() > 12 && self.id.bytes().all(|b| b.is_ascii_hexdigit());
        if is_hex { &self.id[..12] } else { &self.id }
    }
}

/// What `/proc` says about a process. Fields are best-effort: a process in another namespace or one that exited mid-read has `accessible == false`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProcMeta {
    pub pid: Pid,
    pub accessible: bool,
    pub comm: String,
    pub exe: Option<PathBuf>,
    /// The process's working directory. A bare script argument like `main.py` is resolved against it, so two servers started from different folders keep different identities.
    #[serde(skip)]
    pub cwd: Option<PathBuf>,
    pub cmdline: Vec<String>,
    /// Command lines of the parent and grandparent, where a worker that renamed itself keeps its server's arguments.
    #[serde(skip)]
    pub launcher_cmdlines: Vec<Vec<String>>,
    pub uid: Option<u32>,
    pub user: Option<String>,
    pub ppid: Option<Pid>,
    pub start_ticks: Option<u64>,
    pub container: Option<Container>,
    pub unit: Option<String>,
    pub env_hints: BTreeMap<String, String>,
}

impl ProcMeta {
    /// Executable file name, falling back to the kernel's `comm` when `/proc/<pid>/exe` is unreadable.
    pub fn exe_name(&self) -> &str {
        self.exe
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.comm)
    }

    /// The full command line joined with spaces, for display and substring rules.
    pub fn command_line(&self) -> String {
        self.cmdline.join(" ")
    }

    /// A stable fingerprint of "what program is this": executable, interpreter script and `--type=` role, with volatile parts removed. Used as the cache key for learned identities.
    pub fn signature(&self) -> String {
        let mut parts = vec![self.exe_name().to_string()];
        if let Some(script) = self.script_path() {
            parts.push(script);
        }
        if let Some(role) = self.cmdline.iter().find_map(|a| a.strip_prefix("--type=")) {
            parts.push(format!("type={role}"));
        }
        parts.join(" ")
    }

    /// Whether the signature names one program. An interpreter that was given no script, or whose script stayed relative because the working directory is unreadable, cannot tell two programs apart, so no answer about it is worth caching.
    pub fn identifiable(&self) -> bool {
        !is_interpreter(self.exe_name()) || self.script_path().is_some_and(|s| s.starts_with('/'))
    }

    /// The interpreter's script as an absolute path. A bare `main.py` is resolved against the working directory: `python main.py` in `~/Dev/comfyui` and in `~/AI/Foo` are different programs, and the old key kept only `main.py`. `-m` and `-c` mean inline code, not a script file.
    fn script_path(&self) -> Option<String> {
        if !is_interpreter(self.exe_name()) {
            return None;
        }
        for arg in self.cmdline.iter().skip(1) {
            if arg == "-m" || arg == "-c" {
                return None;
            }
            if arg.starts_with('-') || (!arg.contains('/') && !arg.contains('.')) {
                continue;
            }
            let path = Path::new(arg);
            let resolved = match (path.is_absolute(), self.cwd.as_deref()) {
                (true, _) => path.to_path_buf(),
                (false, Some(cwd)) => cwd.join(path),
                (false, None) => return Some(arg.clone()),
            };
            return Some(clean_path(&resolved));
        }
        None
    }
}

/// True for the runtimes whose first script argument names the program. Version suffixes are ignored, so `python3.12` counts and `shotcut` does not.
pub(crate) fn is_interpreter(exe: &str) -> bool {
    let base = exe.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    matches!(
        base,
        "python" | "node" | "java" | "ruby" | "perl" | "bash" | "sh" | "dash" | "zsh"
    )
}

/// Removes `.` and `..` components without touching the filesystem, so symlinked and missing paths keep the caller's spelling.
fn clean_path(path: &Path) -> String {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

/// How an application is grouped and coloured. Order is the display order in summaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Ai,
    Game,
    Media,
    Creative,
    Browser,
    Desktop,
    Dev,
    System,
    Other,
}

impl Category {
    pub const ALL: [Category; 9] = [
        Self::Ai,
        Self::Game,
        Self::Media,
        Self::Creative,
        Self::Browser,
        Self::Desktop,
        Self::Dev,
        Self::System,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ai => "AI",
            Self::Game => "Game",
            Self::Media => "Video",
            Self::Creative => "Creative",
            Self::Browser => "Browser",
            Self::Desktop => "Desktop",
            Self::Dev => "Dev",
            Self::System => "System",
            Self::Other => "Other",
        }
    }

    /// True for categories whose processes must never be offered for termination.
    pub fn is_protected(self) -> bool {
        matches!(self, Self::Desktop | Self::System)
    }

    pub fn from_label(label: &str) -> Option<Self> {
        let wanted = label.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|c| {
            c.label().to_ascii_lowercase() == wanted
                || format!("{c:?}").to_ascii_lowercase() == wanted
        })
    }
}

/// Where an identity came from, which decides how much to trust it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentitySource {
    Builtin,
    Catalog,
    Learned,
    Fallback,
}

/// A human-readable answer to "what is this process?".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub key: String,
    pub name: String,
    pub category: Category,
    pub description: String,
    pub source: IdentitySource,
}

impl Identity {
    /// The last-resort identity: the program's own name, uncategorised.
    pub fn fallback(meta: &ProcMeta) -> Self {
        let name = meta.exe_name().to_string();
        Self {
            key: format!("exe:{}", meta.signature()),
            description: String::new(),
            name,
            category: Category::Other,
            source: IdentitySource::Fallback,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(exe: &str, args: &[&str]) -> ProcMeta {
        ProcMeta {
            pid: 1,
            accessible: true,
            comm: exe.to_string(),
            exe: Some(PathBuf::from(format!("/usr/bin/{exe}"))),
            cmdline: args.iter().map(|s| s.to_string()).collect(),
            ..ProcMeta::default()
        }
    }

    fn meta_in(exe: &str, args: &[&str], cwd: &str) -> ProcMeta {
        ProcMeta {
            cwd: Some(PathBuf::from(cwd)),
            ..meta(exe, args)
        }
    }

    #[test]
    fn signature_of_plain_binary_is_its_name() {
        assert_eq!(
            meta("ffmpeg", &["ffmpeg", "-i", "a.mp4"]).signature(),
            "ffmpeg"
        );
    }

    #[test]
    fn signature_keeps_absolute_interpreter_script() {
        let m = meta(
            "python3",
            &["python3", "-u", "/srv/ai/ComfyUI/main.py", "--port", "8188"],
        );
        assert_eq!(m.signature(), "python3 /srv/ai/ComfyUI/main.py");
    }

    #[test]
    fn a_bare_script_is_resolved_against_the_working_directory() {
        let m = meta_in(
            "python3.12",
            &[
                "python3.12",
                "main.py",
                "--listen",
                "127.0.0.1",
                "--port",
                "8190",
            ],
            "/home/marcus/Dev/comfyui",
        );
        assert_eq!(m.signature(), "python3.12 /home/marcus/Dev/comfyui/main.py");
        assert!(m.identifiable());
    }

    #[test]
    fn the_same_script_in_two_folders_is_two_programs() {
        let one = meta_in("python3.12", &["python3.12", "main.py"], "/srv/tabby");
        let two = meta_in("python3.12", &["python3.12", "main.py"], "/srv/comfyui");
        assert_ne!(one.signature(), two.signature());
    }

    #[test]
    fn a_script_whose_folder_is_unknown_is_not_cacheable() {
        let unresolved = meta("python3.12", &["python3.12", "main.py"]);
        assert_eq!(unresolved.signature(), "python3.12 main.py");
        assert!(!unresolved.identifiable());
        let no_script = meta("python3.12", &["python3.12", "-c", "print(1)"]);
        assert!(!no_script.identifiable());
        assert!(meta("ffmpeg", &["ffmpeg", "-i", "a.mp4"]).identifiable());
    }

    #[test]
    fn relative_scripts_are_cleaned_before_they_become_a_key() {
        let m = meta_in("python3", &["python3", "./scripts/../main.py"], "/srv/app");
        assert_eq!(m.signature(), "python3 /srv/app/main.py");
    }

    #[test]
    fn inline_code_and_modules_are_not_scripts() {
        let module = meta_in("python3", &["python3", "-m", "http.server", "8000"], "/srv");
        assert_eq!(module.signature(), "python3");
        assert!(!module.identifiable());
        let inline = meta_in("python3", &["python3", "-u", "-c", "print(1)"], "/srv");
        assert_eq!(inline.signature(), "python3");
        assert!(!inline.identifiable());
    }

    #[test]
    fn a_program_whose_name_starts_like_an_interpreter_is_not_one() {
        let m = meta_in("shotcut", &["shotcut", "main.py"], "/srv/app");
        assert_eq!(m.signature(), "shotcut");
        assert!(m.identifiable());
    }

    #[test]
    fn signature_keeps_chromium_role() {
        let m = meta(
            "vivaldi-bin",
            &[
                "vivaldi-bin",
                "--type=gpu-process",
                "--ozone-platform=wayland",
            ],
        );
        assert_eq!(m.signature(), "vivaldi-bin type=gpu-process");
    }

    #[test]
    fn exe_name_falls_back_to_comm() {
        let mut m = meta("x", &[]);
        m.exe = None;
        m.comm = "mystery".into();
        assert_eq!(m.exe_name(), "mystery");
    }

    #[test]
    fn container_short_id_truncates_hex_only() {
        let docker = Container {
            runtime: ContainerRuntime::Docker,
            id: "3f2a9c1d4b7e8a6f0123456789abcdef".into(),
        };
        assert_eq!(docker.short_id(), "3f2a9c1d4b7e");
        let flatpak = Container {
            runtime: ContainerRuntime::Flatpak,
            id: "org.mozilla.firefox".into(),
        };
        assert_eq!(flatpak.short_id(), "org.mozilla.firefox");
    }

    #[test]
    fn category_parses_labels_and_variants() {
        assert_eq!(Category::from_label("AI"), Some(Category::Ai));
        assert_eq!(Category::from_label(" game "), Some(Category::Game));
        assert_eq!(Category::from_label("video"), Some(Category::Media));
        assert_eq!(Category::from_label("media"), Some(Category::Media));
        assert_eq!(Category::from_label("nonsense"), None);
    }

    #[test]
    fn protected_categories_are_desktop_and_system() {
        let protected: Vec<_> = Category::ALL
            .into_iter()
            .filter(|c| c.is_protected())
            .collect();
        assert_eq!(protected, vec![Category::Desktop, Category::System]);
    }
}
