//! What a model server is serving. Under llama-swap that is the name the user gave the model in its config; otherwise the name or model file the server was started with.

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::llm::client::normalise_root;
use crate::types::{ContainerRuntime, Pid, ProcMeta};

const TIMEOUT: Duration = Duration::from_millis(500);
const NAME_FLAGS: [&str; 2] = ["--served-model-name", "--alias"];
const MODEL_FLAGS: [&str; 5] = ["--model-path", "--model", "-m", "--hf-repo", "-hf"];
const PACKAGING_SUFFIXES: [&str; 3] = ["-gguf", "_gguf", ".gguf"];
const SPLIT_SUFFIX_LEN: usize = "-00001-of-00003".len();
const NAME_LIMIT: usize = 28;

/// How often the background thread asks llama-swap.
#[derive(Clone, Copy, Debug)]
pub struct Cadence {
    /// Between two reads while llama-swap answers.
    pub refresh: Duration,
    /// Between two reads of a server that answered but is not llama-swap.
    pub retry: Duration,
    /// The least time between two reads, however many processes appear.
    pub min_gap: Duration,
}

impl Default for Cadence {
    fn default() -> Self {
        Self {
            refresh: Duration::from_secs(5),
            retry: Duration::from_secs(300),
            min_gap: Duration::from_secs(1),
        }
    }
}

/// A model llama-swap reports as loaded or loading.
#[derive(Clone, Debug, PartialEq)]
pub struct RunningModel {
    pub id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub port: Option<u16>,
}

/// What one server process serves, ready to name its row.
#[derive(Clone, Debug, PartialEq)]
pub struct Served {
    /// The model as the server's own arguments name it, in full. It keys the row, so the row stays the same whether or not llama-swap answers.
    pub id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    /// Whether `name` is llama-swap's display name rather than the server's own argument.
    pub named_by_llama_swap: bool,
}

/// llama-swap's list of running models, kept current by a background thread so the sampling thread never waits on the network.
#[derive(Default)]
pub struct ServedModels {
    running: Arc<Mutex<Vec<RunningModel>>>,
    nudge: Option<Sender<()>>,
    seen: HashSet<Pid>,
}

/// What one read of `/running` found.
#[derive(Debug, PartialEq)]
enum Answer {
    Running(Vec<RunningModel>),
    NotLlamaSwap,
    Unreachable,
}

impl ServedModels {
    /// Reads llama-swap at `base_url` when it runs on this machine; a remote server's ports say nothing about local processes. The first read happens before this returns, so a one-shot report already has the names.
    pub fn at(base_url: &str) -> Self {
        Self::polling(base_url, Cadence::default())
    }

    pub fn polling(base_url: &str, cadence: Cadence) -> Self {
        let root = normalise_root(base_url);
        if !is_loopback(&root) {
            return Self::default();
        }
        let agent = loopback_agent();
        let running = Arc::new(Mutex::new(Vec::new()));
        let first = fetch_running(&agent, &root);
        apply(&mut lock(&running), &first);
        let (nudge, nudges) = mpsc::channel();
        let shared = Arc::clone(&running);
        let spawned = thread::Builder::new()
            .name("gpulens-llama-swap".into())
            .spawn(move || poll(&agent, &root, &shared, &nudges, cadence, first));
        Self {
            running,
            nudge: spawned.is_ok().then_some(nudge),
            seen: HashSet::new(),
        }
    }

    /// A fixed list, for tests.
    #[cfg(test)]
    pub fn with_running(running: Vec<RunningModel>) -> Self {
        Self {
            running: Arc::new(Mutex::new(running)),
            ..Self::default()
        }
    }

    /// Wakes the background thread when a process shows up that was not there on the last sample, so a model that just loaded is named within a second.
    pub fn refresh(&mut self, live: &HashSet<Pid>) {
        if let Some(nudge) = &self.nudge
            && !live.is_subset(&self.seen)
        {
            let _ = nudge.send(());
        }
        self.seen.clone_from(live);
    }

    /// The model `meta` serves: llama-swap's entry for its served name, else for its port, else what its own arguments say.
    pub fn served_by(&self, meta: &ProcMeta) -> Option<Served> {
        let own = own_name(meta);
        let running = lock(&self.running);
        let by_name = flag_value(meta, &NAME_FLAGS)
            .and_then(|name| running.iter().find(|model| model.id == name));
        let managed = by_name.or_else(|| {
            let port = host_port(meta)?;
            running.iter().find(|model| model.port == Some(port))
        });
        match managed {
            Some(model) => Some(Served {
                id: own,
                name: model.name.clone().unwrap_or_else(|| model.id.clone()),
                description: model.description.clone(),
                named_by_llama_swap: true,
            }),
            None => own.map(|own| Served {
                name: own.chars().take(NAME_LIMIT).collect(),
                id: Some(own),
                description: None,
                named_by_llama_swap: false,
            }),
        }
    }
}

/// The background loop: a read every `cadence.refresh`, or soon after a nudge but never twice within `cadence.min_gap`. A server that is not llama-swap is read again only every `cadence.retry`, and nudges do not wake it. Ends when the `ServedModels` is dropped.
fn poll(
    agent: &ureq::Agent,
    root: &str,
    running: &Mutex<Vec<RunningModel>>,
    nudges: &Receiver<()>,
    cadence: Cadence,
    mut answer: Answer,
) {
    let mut fetched_at = Instant::now();
    loop {
        let not_llama_swap = answer == Answer::NotLlamaSwap;
        let quiet = if not_llama_swap {
            cadence.retry
        } else {
            cadence.refresh
        };
        match nudges.recv_timeout(quiet.saturating_sub(fetched_at.elapsed())) {
            Ok(()) if not_llama_swap => continue,
            Ok(()) => thread::sleep(cadence.min_gap.saturating_sub(fetched_at.elapsed())),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        while nudges.try_recv().is_ok() {}
        answer = fetch_running(agent, root);
        fetched_at = Instant::now();
        apply(&mut lock(running), &answer);
    }
}

/// Takes in a fresh list. A server that stopped answering keeps the last list, so a slow reply does not rename rows back and forth; one that answers but is not llama-swap leaves no names behind.
fn apply(running: &mut Vec<RunningModel>, answer: &Answer) {
    match answer {
        Answer::Running(list) => running.clone_from(list),
        Answer::NotLlamaSwap => running.clear(),
        Answer::Unreachable => {}
    }
}

fn lock(running: &Mutex<Vec<RunningModel>>) -> MutexGuard<'_, Vec<RunningModel>> {
    running.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An agent for loopback only: proxy settings from the environment would send a local request to a remote proxy.
fn loopback_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .into()
}

fn fetch_running(agent: &ureq::Agent, root: &str) -> Answer {
    let Ok(mut response) = agent.get(&format!("{root}/running")).call() else {
        return Answer::Unreachable;
    };
    let status = response.status().as_u16();
    if status >= 500 {
        return Answer::Unreachable;
    }
    let body = response.body_mut().read_json::<Value>().ok();
    match body
        .as_ref()
        .filter(|_| (200..300).contains(&status))
        .and_then(parse_running)
    {
        Some(list) => Answer::Running(list),
        None => Answer::NotLlamaSwap,
    }
}

/// llama-swap's `/running` reply: each model's id, display name, descriptor and the port of its upstream server.
fn parse_running(body: &Value) -> Option<Vec<RunningModel>> {
    let entries = body.get("running")?.as_array()?;
    Some(
        entries
            .iter()
            .filter_map(|entry| {
                let text = |key: &str| {
                    entry
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                };
                Some(RunningModel {
                    id: text("model")?,
                    name: text("name"),
                    description: text("description"),
                    port: text("proxy").as_deref().and_then(port_of_url),
                })
            })
            .collect(),
    )
}

/// The `--port` a server listens on, when that port is on the host network where llama-swap's upstream ports live. Docker-style containers have a network of their own, so their ports cannot be compared.
fn host_port(meta: &ProcMeta) -> Option<u16> {
    let on_host = meta.container.as_ref().is_none_or(|container| {
        matches!(
            container.runtime,
            ContainerRuntime::Flatpak | ContainerRuntime::Snap
        )
    });
    on_host.then(|| flag_value(meta, &["--port"])?.parse().ok())?
}

/// The command lines that describe a server: its own first, then its launchers', since vLLM and SGLang workers rename themselves and keep their arguments only in the parent.
fn launch_lines(meta: &ProcMeta) -> impl Iterator<Item = &[String]> {
    std::iter::once(meta.cmdline.as_slice()).chain(meta.launcher_cmdlines.iter().map(Vec::as_slice))
}

/// The value of the first of `flags` set, as `--flag value` or `--flag=value`, nearest command line first.
fn flag_value<'a>(meta: &'a ProcMeta, flags: &[&str]) -> Option<&'a str> {
    launch_lines(meta).find_map(|line| value_in(line, flags))
}

/// The value of the earliest-listed flag in `flags` that `line` sets.
fn value_in<'a>(line: &'a [String], flags: &[&str]) -> Option<&'a str> {
    flags.iter().find_map(|flag| {
        line.iter().enumerate().find_map(|(index, arg)| {
            if arg == flag {
                line.get(index + 1).map(String::as_str)
            } else {
                arg.strip_prefix(flag)?.strip_prefix('=')
            }
        })
    })
}

/// The model argument: a model path, file or Hugging Face repository flag, or the first argument after a `serve` subcommand (`vllm serve org/model`). For Python, `-m` names the module being run, not the model.
fn model_reference(meta: &ProcMeta) -> Option<&str> {
    launch_lines(meta).find_map(|line| {
        let runs_python = line.first().is_some_and(|program| {
            program
                .rsplit('/')
                .next()
                .unwrap_or(program)
                .starts_with("python")
        });
        let flags: Vec<&str> = MODEL_FLAGS
            .into_iter()
            .filter(|flag| !(runs_python && *flag == "-m"))
            .collect();
        value_in(line, &flags).or_else(|| {
            let serve = line.iter().position(|arg| arg == "serve")?;
            line.get(serve + 1)
                .map(String::as_str)
                .filter(|arg| !arg.starts_with('-'))
        })
    })
}

/// The server's own name for its model: the served name it was given, else the model file or repository without its packaging and quantisation tags.
fn own_name(meta: &ProcMeta) -> Option<String> {
    let name = flag_value(meta, &NAME_FLAGS)
        .map(str::to_owned)
        .or_else(|| model_reference(meta).map(model_stem))?;
    (!name.is_empty()).then_some(name)
}

/// The model's own name in a file path or repository reference: `/m/Bolt-74B-F16-00001-of-00003.gguf` and `unsloth/Bolt-74B-GGUF:Q4_K_M` both give `Bolt-74B`.
fn model_stem(reference: &str) -> String {
    let last = reference
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(reference);
    let without_tag = last.split(':').next().unwrap_or(last);
    let without_extension = without_tag.strip_suffix(".gguf").unwrap_or(without_tag);
    strip_quantisation(strip_packaging(strip_split_suffix(without_extension))).to_owned()
}

/// Drops the `-00001-of-00003` part of a model split across several files.
fn strip_split_suffix(stem: &str) -> &str {
    let Some(at) = stem.len().checked_sub(SPLIT_SUFFIX_LEN) else {
        return stem;
    };
    let Some(suffix) = stem.get(at..) else {
        return stem;
    };
    let bytes = suffix.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if bytes[0] == b'-' && digits(1..6) && &bytes[6..10] == b"-of-" && digits(10..15) {
        &stem[..at]
    } else {
        stem
    }
}

/// Drops a `-GGUF` repository suffix, which says how the model is packaged rather than what it is.
fn strip_packaging(stem: &str) -> &str {
    let lower = stem.to_ascii_lowercase();
    PACKAGING_SUFFIXES
        .iter()
        .find(|suffix| lower.len() > suffix.len() && lower.ends_with(*suffix))
        .map_or(stem, |suffix| &stem[..stem.len() - suffix.len()])
}

/// Drops a trailing quantisation tag such as `-Q4_K_M`, `-q8_0` or `-f16`, which says how the model was compressed rather than what it is.
fn strip_quantisation(stem: &str) -> &str {
    let lower = stem.to_ascii_lowercase();
    let tag_start = lower
        .rmatch_indices(['-', '_', '.'])
        .find_map(|(index, _)| {
            let tag = &lower[index + 1..];
            let quant = tag.starts_with('q') && tag[1..].starts_with(|c: char| c.is_ascii_digit())
                || tag.starts_with("iq") && tag[2..].starts_with(|c: char| c.is_ascii_digit())
                || matches!(tag, "f16" | "f32" | "bf16" | "fp16");
            quant.then_some(index)
        });
    match tag_start {
        Some(index) if index > 0 => &stem[..index],
        _ => stem,
    }
}

fn authority(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split('/').next().unwrap_or(rest)
}

fn port_of_url(url: &str) -> Option<u16> {
    authority(url).rsplit_once(':')?.1.parse().ok()
}

fn is_loopback(root: &str) -> bool {
    let authority = authority(root);
    let host = match authority.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(""),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    host.eq_ignore_ascii_case("localhost")
        || host == "::1"
        || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use httpmock::MockServer;
    use serde_json::json;

    use super::*;
    use crate::types::Container;

    const FAST: Cadence = Cadence {
        refresh: Duration::from_millis(300),
        retry: Duration::from_secs(60),
        min_gap: Duration::from_millis(50),
    };

    fn process(cmdline: &[&str], launchers: &[&[&str]]) -> ProcMeta {
        let owned = |line: &[&str]| line.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        ProcMeta {
            pid: 7,
            accessible: true,
            cmdline: owned(cmdline),
            launcher_cmdlines: launchers.iter().map(|line| owned(line)).collect(),
            ..ProcMeta::default()
        }
    }

    fn in_docker(meta: ProcMeta) -> ProcMeta {
        ProcMeta {
            container: Some(Container {
                runtime: ContainerRuntime::Docker,
                id: "3f2a9c1d4b7e8a6f".into(),
            }),
            ..meta
        }
    }

    fn running(id: &str, name: &str, description: &str, port: u16) -> RunningModel {
        RunningModel {
            id: id.into(),
            name: Some(name.into()),
            description: Some(description.into()),
            port: Some(port),
        }
    }

    fn swap() -> ServedModels {
        ServedModels::with_running(vec![
            running(
                "bolt-abliterated",
                "Bolt Unchained",
                "Nemotron 3.5 Bolt 74B · Uncensored · llama.cpp · IQ2 · DFlash · 256K",
                10011,
            ),
            running(
                "groot-19b-a3b-nvfp4",
                "Groot",
                "Groot 19B · vLLM · NVFP4 · MTP · 256K",
                10006,
            ),
        ])
    }

    /// Waits up to two seconds for the mock to have been read `calls` times.
    fn wait_for_calls(mock: &httpmock::Mock<'_>, calls: usize) -> usize {
        let deadline = Instant::now() + Duration::from_secs(2);
        while mock.calls() < calls && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        mock.calls()
    }

    #[test]
    fn a_vllm_worker_is_named_through_its_launcher_served_name() {
        let worker = in_docker(process(
            &["VLLM::EngineCore"],
            &[&[
                "/usr/bin/python3",
                "/usr/local/bin/vllm",
                "serve",
                "GrootTeam/Groot-19B-A3B-261023-NVFP4",
                "--served-model-name",
                "groot-19b-a3b-nvfp4",
            ]],
        ));
        let served = swap().served_by(&worker).expect("served");
        assert_eq!(served.name, "Groot");
        assert_eq!(served.id.as_deref(), Some("groot-19b-a3b-nvfp4"));
        assert_eq!(
            served.description.as_deref(),
            Some("Groot 19B · vLLM · NVFP4 · MTP · 256K")
        );
        assert!(served.named_by_llama_swap);
    }

    #[test]
    fn a_llama_server_is_matched_by_its_port_and_keyed_by_its_file() {
        let server = process(
            &[
                "llama-server",
                "--port",
                "10011",
                "-m",
                "/models/Bolt-74B-Abliterated-IQ2_M.gguf",
            ],
            &[],
        );
        let served = swap().served_by(&server).expect("served");
        assert_eq!(served.name, "Bolt Unchained");
        assert_eq!(served.id.as_deref(), Some("Bolt-74B-Abliterated"));
    }

    #[test]
    fn port_matching_reads_the_equals_form() {
        let server = process(
            &["sglang::scheduler"],
            &[&["sglang", "serve", "--port=10006"]],
        );
        assert_eq!(
            swap().served_by(&server).map(|s| s.name),
            Some("Groot".into())
        );
    }

    #[test]
    fn a_served_name_outranks_a_port_that_belongs_to_another_model() {
        let server = process(
            &[
                "vllm",
                "serve",
                "Org/X",
                "--served-model-name",
                "groot-19b-a3b-nvfp4",
                "--port",
                "10011",
            ],
            &[],
        );
        assert_eq!(
            swap().served_by(&server).map(|s| s.name),
            Some("Groot".into())
        );
    }

    #[test]
    fn ports_inside_a_container_are_not_compared_with_llama_swap_ports() {
        let other = in_docker(process(
            &["vllm", "serve", "Org/Other-7B", "--port", "10011"],
            &[],
        ));
        let served = swap().served_by(&other).expect("served");
        assert_eq!(served.name, "Other-7B");
        assert!(!served.named_by_llama_swap);
    }

    #[test]
    fn a_server_without_its_own_model_name_gets_no_key_suffix_either_way() {
        let server = process(&["llama-server", "--port", "10011"], &[]);
        let managed = swap().served_by(&server).expect("served");
        assert_eq!(
            (managed.id, managed.name.as_str()),
            (None, "Bolt Unchained")
        );
        assert!(ServedModels::default().served_by(&server).is_none());
    }

    #[test]
    fn without_llama_swap_the_server_keeps_its_own_names() {
        let none = ServedModels::default();
        let name = |meta: &ProcMeta| none.served_by(meta).map(|s| s.name);
        let vllm = process(
            &["VLLM::EngineCore"],
            &[&["vllm", "serve", "Org/Some-Model-8B"]],
        );
        let sglang = process(
            &[
                "python3",
                "-m",
                "sglang.launch_server",
                "--model-path",
                "/m/Qwen3-8B/",
            ],
            &[],
        );
        let named = process(
            &["vllm", "serve", "Org/Model", "--served-model-name", "chat"],
            &[],
        );
        let from_hub = process(
            &["llama-server", "-hf", "unsloth/Qwen3-8B-GGUF:Q4_K_M"],
            &[],
        );
        assert_eq!(name(&vllm), Some("Some-Model-8B".into()));
        assert_eq!(name(&sglang), Some("Qwen3-8B".into()));
        assert_eq!(name(&named), Some("chat".into()));
        assert_eq!(name(&from_hub), Some("Qwen3-8B".into()));
        assert_eq!(
            name(&process(&["python3", "-m", "sglang.launch_server"], &[])),
            None
        );
        assert_eq!(name(&process(&["vllm"], &[])), None);
    }

    #[test]
    fn long_names_are_shortened_for_the_row_but_keyed_in_full() {
        let a = process(
            &["vllm", "serve", "Org/Qwen3-Coder-Next-80B-A3B-Instruct-FP8"],
            &[],
        );
        let b = process(
            &["vllm", "serve", "Org/Qwen3-Coder-Next-80B-A3B-Instruct-FP4"],
            &[],
        );
        let none = ServedModels::default();
        let (a, b) = (
            none.served_by(&a).expect("a"),
            none.served_by(&b).expect("b"),
        );
        assert_eq!(a.name, b.name);
        assert_eq!(a.name.chars().count(), NAME_LIMIT);
        assert_ne!(a.id, b.id);
    }

    #[test]
    fn model_names_lose_packaging_split_and_quantisation_tags() {
        assert_eq!(
            model_stem("/m/Bolt-74B-Abliterated-F16-00001-of-00003.gguf"),
            "Bolt-74B-Abliterated"
        );
        assert_eq!(
            model_stem("/m/Bolt-74B-Abliterated-00002-of-00003.gguf"),
            "Bolt-74B-Abliterated"
        );
        assert_eq!(model_stem("unsloth/Qwen3-8B-GGUF:Q4_K_M"), "Qwen3-8B");
        assert_eq!(
            model_stem("GrootTeam/Groot-19B-A3B-261023-NVFP4"),
            "Groot-19B-A3B-261023-NVFP4"
        );
        assert_eq!(
            model_stem("/m/Qwen3-4B-Instruct-2507-Q4_K_M.gguf"),
            "Qwen3-4B-Instruct-2507"
        );
        assert_eq!(model_stem("gguf"), "gguf");
        assert_eq!(strip_quantisation("unrager-4b-q8_0"), "unrager-4b");
        assert_eq!(strip_quantisation("llama-3.1-8b-f16"), "llama-3.1-8b");
        assert_eq!(strip_quantisation("mistral-7b-iq4_xs"), "mistral-7b");
        assert_eq!(strip_quantisation("q4-experiment"), "q4-experiment");
        assert_eq!(strip_split_suffix("é-00001-of-00003"), "é");
        assert_eq!(strip_split_suffix("short"), "short");
    }

    #[test]
    fn running_models_are_parsed_with_blank_fields_dropped() {
        let body = json!({"running": [
            {"model": "groot", "name": "Groot", "description": "Groot 19B", "proxy": "http://localhost:10006"},
            {"model": "unrager-4b", "name": "", "description": " ", "proxy": "http://127.0.0.1:10025/"},
            {"name": "no id"}
        ]});
        assert_eq!(
            parse_running(&body),
            Some(vec![
                running("groot", "Groot", "Groot 19B", 10006),
                RunningModel {
                    id: "unrager-4b".into(),
                    name: None,
                    description: None,
                    port: Some(10025),
                },
            ])
        );
        assert_eq!(parse_running(&json!({"data": []})), None);
    }

    #[test]
    fn a_failed_read_keeps_the_names_and_a_foreign_server_clears_them() {
        let mut list = vec![running("groot", "Groot", "Groot 19B", 10006)];
        apply(&mut list, &Answer::Unreachable);
        assert_eq!(list.len(), 1);
        apply(&mut list, &Answer::NotLlamaSwap);
        assert!(list.is_empty());
        apply(
            &mut list,
            &Answer::Running(vec![running("bolt", "Bolt", "Bolt 74B", 1)]),
        );
        assert_eq!(list[0].id, "bolt");
    }

    #[test]
    fn only_servers_on_this_machine_are_asked() {
        for url in [
            "http://127.0.0.1:8081",
            "http://localhost:8081/v1",
            "http://[::1]:8081",
            "http://127.0.0.2",
        ] {
            assert!(is_loopback(&normalise_root(url)), "{url}");
        }
        for url in [
            "http://192.168.1.5:8081",
            "https://api.example.com/v1",
            "http://[fe80::1]:80",
        ] {
            assert!(!is_loopback(&normalise_root(url)), "{url}");
        }
        assert!(ServedModels::at("http://192.168.1.5:8081").nudge.is_none());
    }

    #[test]
    fn the_first_read_is_ready_at_once_and_new_processes_nudge_another() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method("GET").path("/running");
            then.status(200).json_body(json!({"running": [
                {"model": "groot", "name": "Groot", "proxy": "http://localhost:10006"}
            ]}));
        });
        let mut served = ServedModels::polling(&format!("{}/v1", server.base_url()), FAST);
        let llama = process(&["llama-server", "--port", "10006"], &[]);
        assert_eq!(
            served.served_by(&llama).map(|s| s.name),
            Some("Groot".into())
        );
        assert_eq!(mock.calls(), 1);
        served.refresh(&[1, 2].into());
        assert_eq!(wait_for_calls(&mock, 2), 2);
        served.refresh(&[1, 2].into());
        served.refresh(&[1].into());
        thread::sleep(Duration::from_millis(100));
        assert_eq!(mock.calls(), 2, "known processes do not trigger reads");
        assert_eq!(
            wait_for_calls(&mock, 3),
            3,
            "the regular refresh still runs"
        );
    }

    #[test]
    fn a_server_that_is_not_llama_swap_is_left_alone() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method("GET").path("/running");
            then.status(404);
        });
        let mut served = ServedModels::polling(&server.base_url(), FAST);
        for pid in 1..20 {
            served.refresh(&[pid].into());
        }
        thread::sleep(FAST.refresh * 2);
        assert_eq!(mock.calls(), 1);
        assert!(lock(&served.running).is_empty());
    }
}
