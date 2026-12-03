//! "What is this process?": the user's catalog first, then built-in rules, then anything the language model has learned.

pub mod rules;
pub mod served;
pub mod steam;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use crate::catalog::Catalog;
use crate::types::{Category, Identity, IdentitySource, Pid, ProcMeta};

use served::ServedModels;

const MODEL_SERVERS: [&str; 3] = ["llama-server", "vllm", "sglang"];

pub struct Identifier {
    steam: steam::SteamLibrary,
    catalog: Arc<Mutex<Catalog>>,
    served: ServedModels,
}

impl Identifier {
    pub fn new(catalog: Arc<Mutex<Catalog>>) -> Self {
        Self {
            steam: steam::SteamLibrary::discover(),
            catalog,
            served: ServedModels::default(),
        }
    }

    /// The identifier for this machine, naming model servers through the llama-swap at `base_url`. Demo processes are made up, so they keep their plain names.
    pub fn for_machine(catalog: Arc<Mutex<Catalog>>, base_url: Option<&str>, demo: bool) -> Self {
        let mut identifier = Self::new(catalog);
        if let Some(base_url) = base_url.filter(|_| !demo) {
            identifier.served = ServedModels::at(base_url);
        }
        identifier
    }

    /// Tells the llama-swap reader which processes are on the GPU, so a new one is named soon.
    pub fn refresh_served(&mut self, live: &HashSet<Pid>) {
        self.served.refresh(live);
    }

    /// An identifier with an empty catalog and no Steam libraries, for tests and one-shot tools.
    #[cfg(test)]
    pub fn without_catalog() -> Self {
        Self {
            steam: steam::SteamLibrary::with_roots(Vec::new()),
            catalog: Arc::new(Mutex::new(Catalog::empty())),
            served: ServedModels::default(),
        }
    }

    /// Whether the language model recently gave up on this program, so asking again would only wake it for nothing.
    pub fn recently_declined(&self, signature: &str) -> bool {
        self.catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .recently_declined(signature)
    }

    /// Never fails: the worst case is the program's own name.
    pub fn identify(&self, meta: &ProcMeta) -> Identity {
        if !meta.accessible || meta.exe_name().is_empty() {
            return hidden(meta);
        }
        let signature = meta.signature();
        let known = {
            let catalog = self
                .catalog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if meta.identifiable() {
                catalog.lookup(&signature)
            } else {
                catalog.lookup_user(&signature)
            }
        };
        if let Some(identity) = known
            .as_ref()
            .filter(|i| i.source == IdentitySource::Catalog)
        {
            return identity.clone();
        }
        if let Some(identity) = rules::classify(meta, &self.steam) {
            return self.name_served_model(identity, meta);
        }
        known.unwrap_or_else(|| Identity::fallback(meta))
    }
}

impl Identifier {
    /// Several model servers often run side by side, so each is named after what it serves: the name the model has in llama-swap when it runs there, else the model it was started with.
    fn name_served_model(&self, identity: Identity, meta: &ProcMeta) -> Identity {
        let engine = identity.key.split(['@', ':']).next().unwrap_or_default();
        if !MODEL_SERVERS.contains(&engine) {
            return identity;
        }
        let Some(served) = self.served.served_by(meta) else {
            return identity;
        };
        let name = if served.named_by_llama_swap {
            served.name
        } else {
            format!("{} · {}", identity.name, served.name)
        };
        let description = match served.description {
            Some(descriptor) => format!("{descriptor}. {}", identity.description),
            None => identity.description,
        };
        let key = match served.id {
            Some(id) => format!("{}:{}", identity.key, id.to_lowercase()),
            None => identity.key,
        };
        Identity {
            key,
            name,
            description,
            ..identity
        }
    }
}

/// A process whose `/proc` entry cannot be read, usually because another user or a container owns it.
fn hidden(meta: &ProcMeta) -> Identity {
    Identity {
        key: format!("pid:{}", meta.pid),
        name: format!("process {}", meta.pid),
        category: Category::Other,
        description: "Details are hidden: it belongs to another user or container.".into(),
        source: IdentitySource::Fallback,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn meta(exe: &str, args: &[&str]) -> ProcMeta {
        ProcMeta {
            pid: 7,
            accessible: true,
            comm: exe.into(),
            exe: Some(PathBuf::from(format!("/usr/bin/{exe}"))),
            cmdline: args.iter().map(|s| s.to_string()).collect(),
            ..ProcMeta::default()
        }
    }

    #[test]
    fn rules_name_known_programs() {
        let identity =
            Identifier::without_catalog().identify(&meta("llama-server", &["llama-server"]));
        assert_eq!(identity.category, Category::Ai);
        assert_eq!(identity.source, IdentitySource::Builtin);
    }

    #[test]
    fn llama_servers_are_told_apart_by_their_model_file() {
        let identifier = Identifier::without_catalog();
        let a = identifier.identify(&meta(
            "llama-server",
            &[
                "llama-server",
                "-m",
                "/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
                "--port",
                "1",
            ],
        ));
        let b = identifier.identify(&meta(
            "llama-server",
            &["llama-server", "--model", "/models/other.gguf"],
        ));
        assert_eq!(a.name, "llama.cpp server · Qwen3-4B-Instruct-2507");
        assert_eq!(b.name, "llama.cpp server · other");
        assert_ne!(a.key, b.key);
        assert_eq!(a.category, Category::Ai);
    }

    #[test]
    fn model_servers_under_llama_swap_wear_its_display_name() {
        let mut identifier = Identifier::without_catalog();
        identifier.served = ServedModels::with_running(vec![served::RunningModel {
            id: "groot-19b-a3b-nvfp4".into(),
            name: Some("Groot".into()),
            description: Some("Groot 19B · vLLM · NVFP4 · MTP · 256K".into()),
            port: Some(10006),
        }]);
        let worker = ProcMeta {
            comm: "VLLM::EngineCor".into(),
            exe: Some(PathBuf::from("/usr/bin/python3.12")),
            cmdline: vec!["VLLM::EngineCore".into()],
            launcher_cmdlines: vec![
                [
                    "vllm",
                    "serve",
                    "GrootTeam/Groot",
                    "--served-model-name",
                    "groot-19b-a3b-nvfp4",
                ]
                .map(String::from)
                .to_vec(),
            ],
            ..meta("python3.12", &[])
        };
        let identity = identifier.identify(&worker);
        assert_eq!(identity.name, "Groot");
        assert_eq!(identity.key, "vllm:groot-19b-a3b-nvfp4");
        assert!(
            identity
                .description
                .starts_with("Groot 19B · vLLM · NVFP4 · MTP · 256K. Serves")
        );
        let unmanaged = identifier.identify(&meta("vllm", &["vllm", "serve", "Org/Other-7B"]));
        assert_eq!(unmanaged.name, "vLLM · Other-7B");
    }

    #[test]
    fn llama_server_without_a_model_argument_keeps_the_plain_name() {
        let identity =
            Identifier::without_catalog().identify(&meta("llama-server", &["llama-server"]));
        assert_eq!(identity.name, "llama.cpp server");
    }

    #[test]
    fn unknown_programs_fall_back_to_their_name() {
        let identity =
            Identifier::without_catalog().identify(&meta("mystery-tool", &["mystery-tool"]));
        assert_eq!(identity.name, "mystery-tool");
        assert_eq!(identity.source, IdentitySource::Fallback);
    }

    #[test]
    fn inaccessible_processes_get_a_pid_identity() {
        let hidden_meta = ProcMeta {
            pid: 99,
            ..ProcMeta::default()
        };
        let identity = Identifier::without_catalog().identify(&hidden_meta);
        assert_eq!(identity.key, "pid:99");
    }

    #[test]
    fn learned_names_fill_gaps_but_never_override_rules() {
        let catalog = Arc::new(Mutex::new(Catalog::empty()));
        catalog.lock().unwrap().record_learned(
            "mystery-tool",
            "Mystery Tool",
            Category::Creative,
            "Does art.",
            "m",
        );
        catalog.lock().unwrap().record_learned(
            "llama-server",
            "Wrong",
            Category::Game,
            "Wrong.",
            "m",
        );
        let identifier = Identifier {
            steam: steam::SteamLibrary::with_roots(Vec::new()),
            catalog,
            served: ServedModels::default(),
        };
        let learned = identifier.identify(&meta("mystery-tool", &["mystery-tool"]));
        assert_eq!(
            (learned.name.as_str(), learned.source),
            ("Mystery Tool", IdentitySource::Learned)
        );
        let ruled = identifier.identify(&meta("llama-server", &["llama-server"]));
        assert_eq!(ruled.source, IdentitySource::Builtin);
        assert_ne!(ruled.name, "Wrong");
    }

    fn comfy_meta(cwd: Option<&str>) -> ProcMeta {
        ProcMeta {
            cwd: cwd.map(PathBuf::from),
            ..meta(
                "python3.12",
                &[
                    "python3.12",
                    "main.py",
                    "--listen",
                    "127.0.0.1",
                    "--port",
                    "8190",
                ],
            )
        }
    }

    #[test]
    fn a_wrong_answer_for_a_bare_main_py_cannot_rename_comfyui() {
        let catalog = Arc::new(Mutex::new(Catalog::empty()));
        catalog.lock().unwrap().record_learned(
            "python3.12 main.py",
            "omp-bridge",
            Category::Dev,
            "A Python script running a local server.",
            "m",
        );
        let identifier = Identifier {
            steam: steam::SteamLibrary::with_roots(Vec::new()),
            catalog,
            served: ServedModels::default(),
        };
        let identity = identifier.identify(&comfy_meta(Some("/home/marcus/Dev/comfyui")));
        assert_eq!(identity.name, "ComfyUI");
        assert_eq!(identity.source, IdentitySource::Builtin);
    }

    #[test]
    fn a_program_whose_own_folder_is_unknown_never_wears_a_learned_name() {
        let catalog = Arc::new(Mutex::new(Catalog::empty()));
        catalog.lock().unwrap().record_learned(
            "python3.12 main.py",
            "omp-bridge",
            Category::Dev,
            "A Python script running a local server.",
            "m",
        );
        let identifier = Identifier {
            steam: steam::SteamLibrary::with_roots(Vec::new()),
            catalog,
            served: ServedModels::default(),
        };
        let identity = identifier.identify(&comfy_meta(None));
        assert_eq!(identity.source, IdentitySource::Fallback);
        assert_eq!(identity.name, "python3.12");
    }

    #[test]
    fn a_bare_main_py_in_a_comfyui_folder_is_named_from_the_process_table() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("3716713");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("stat"),
            "3716713 (python3.12) S 4053275 1 1 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 999 0 0\n",
        )
        .unwrap();
        std::fs::write(dir.join("comm"), "python3.12\n").unwrap();
        std::fs::write(
            dir.join("cmdline"),
            b"python3.12\x00main.py\x00--listen\x00127.0.0.1\x00--port\x008190\x00",
        )
        .unwrap();
        std::fs::write(
            dir.join("status"),
            "Name:\tpython3.12\nUid:\t1000\t1000\t1000\t1000\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("/home/marcus/Dev/comfyui", dir.join("cwd")).unwrap();
        std::os::unix::fs::symlink("/usr/bin/python3.12", dir.join("exe")).unwrap();

        let mut reader = crate::procinfo::ProcReader::with_root(root.path());
        let meta = reader.read(3716713);
        assert_eq!(
            meta.signature(),
            "python3.12 /home/marcus/Dev/comfyui/main.py"
        );
        let identity = Identifier::without_catalog().identify(&meta);
        assert_eq!(identity.name, "ComfyUI");
        assert_eq!(identity.source, IdentitySource::Builtin);
    }
}
