//! The optional language-model helper: names unknown programs once, and rewrites the situation in friendlier words.
//!
//! Everything here runs on one worker thread. The interface never waits for it, and every answer is validated before it is shown or stored.

use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::catalog::Catalog;
use crate::config::Config;
use crate::llm::client::{ChatClient, JsonRequest};
use crate::llm::discover::{self, Choice, Flavor};
use crate::narrate::{self, Facts};
use crate::types::{Category, ProcMeta};

const QUEUE_DEPTH: usize = 16;
const RETRY_AFTER_UNAVAILABLE: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(600);
const DISCOVERY_TIMEOUT: Duration = Duration::from_millis(1500);
const NOT_CONNECTED: &str = "the AI helper is not connected yet";
const PAUSED: &str = "the AI helper is paused after repeated failures";

/// How the helper should find and talk to a model.
#[derive(Clone, Debug)]
pub struct AiSettings {
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub timeout: Duration,
    pub classify: bool,
    pub narrate: bool,
}

impl AiSettings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            base_url: config.llm.base_url.clone(),
            model: config.llm.model.clone(),
            api_key: config
                .llm
                .api_key_env
                .as_ref()
                .and_then(|name| std::env::var(name).ok()),
            timeout: Duration::from_secs(config.llm.timeout_secs),
            classify: config.llm.classify,
            narrate: config.llm.narrate,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ClassifyRequest {
    pub signature: String,
    pub executable: String,
    pub command_line: String,
    /// The working directory. It names a program that was started as a generic entry point such as `main.py`.
    pub directory: Option<String>,
    /// What started the process. It says who launched the program, never what the program is.
    pub launcher: Option<String>,
    pub container: Option<String>,
    pub container_id: Option<String>,
    pub unit: Option<String>,
}

impl ClassifyRequest {
    /// The one place that decides what the model is allowed to see, so the sampler and the setup wizard cannot drift apart.
    pub fn for_proc(meta: &ProcMeta) -> Self {
        Self {
            signature: meta.signature(),
            executable: scrub_path(
                &meta
                    .exe
                    .as_ref()
                    .map_or_else(|| meta.comm.clone(), |p| p.display().to_string()),
            ),
            command_line: scrub_command_line(&meta.cmdline),
            directory: meta
                .cwd
                .as_ref()
                .map(|path| scrub_path(&path.display().to_string())),
            launcher: meta
                .launcher_cmdlines
                .first()
                .filter(|args| !args.is_empty())
                .map(|args| scrub_command_line(args)),
            container: meta
                .container
                .as_ref()
                .map(|container| container.runtime.label().to_string()),
            container_id: meta
                .container
                .as_ref()
                .map(|container| container.short_id().to_string()),
            unit: meta.unit.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct NarrateRequest {
    pub situation: u64,
    pub facts: Facts,
}

#[derive(Clone, Debug)]
pub struct ExplainRequest {
    pub key: String,
    pub facts: Facts,
    pub focus: String,
}

#[derive(Clone, Debug)]
pub enum Job {
    Classify(ClassifyRequest),
    Narrate(NarrateRequest),
    Explain(ExplainRequest),
}

/// What the worker reports back to the interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ready {
        endpoint: String,
        model: String,
    },
    Unavailable(String),
    Classified {
        signature: String,
        name: String,
    },
    Narrated {
        situation: u64,
        headline: String,
        tip: Option<String>,
    },
    Explained {
        key: String,
        text: String,
    },
    Rejected(String),
    Failed(String),
}

/// Queue into the worker. Sending never blocks: a full queue just drops the job.
#[derive(Clone)]
pub struct AiHandle {
    jobs: SyncSender<Job>,
}

impl AiHandle {
    pub fn submit(&self, job: Job) -> bool {
        match self.jobs.try_send(job) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => false,
        }
    }
}

pub type Notify = Box<dyn Fn(Outcome) + Send + 'static>;

pub fn spawn(settings: AiSettings, catalog: Arc<Mutex<Catalog>>, notify: Notify) -> AiHandle {
    let (jobs, queue) = mpsc::sync_channel(QUEUE_DEPTH);
    std::thread::Builder::new()
        .name("gpulens-ai".into())
        .spawn(move || Worker::new(settings, catalog, notify).run(queue))
        .expect("spawning the AI worker thread");
    AiHandle { jobs }
}

#[cfg(test)]
pub fn test_handle() -> (AiHandle, Receiver<Job>) {
    let (jobs, queue) = mpsc::sync_channel(QUEUE_DEPTH);
    (AiHandle { jobs }, queue)
}

/// Finds the model to use. A model must have been chosen on purpose (`gpulens setup` or the config file): guessing from whatever happens to be loaded could pick a fine-tuned model that cannot follow instructions, or one someone else is using.
pub fn resolve(settings: &AiSettings) -> Result<(ChatClient, Choice), String> {
    let Some(model) = settings.model.clone() else {
        return Err("not set up yet: run `gpulens setup` to pick a model".to_string());
    };
    if let Some(url) = &settings.base_url {
        let client = ChatClient::new(url, &model, settings.api_key.clone(), settings.timeout);
        let choice = Choice {
            base_url: url.clone(),
            model,
            flavor: Flavor::OpenAiCompat,
            loaded: true,
            warning: None,
        };
        return Ok((client, choice));
    }
    let endpoints = discover::discover(DISCOVERY_TIMEOUT);
    let choice = discover::pick_model(&endpoints, Some(&model))
        .filter(|choice| choice.model == model)
        .ok_or_else(|| format!("{model} was not found on any local model server"))?;
    let client = ChatClient::new(
        &choice.base_url,
        &choice.model,
        settings.api_key.clone(),
        settings.timeout,
    );
    Ok((client, choice))
}

struct Worker {
    settings: AiSettings,
    catalog: Arc<Mutex<Catalog>>,
    notify: Notify,
    client: Option<ChatClient>,
    breaker: Breaker,
}

/// Pauses the helper after repeated failures so a dead server is not hammered.
struct Breaker {
    failures: u32,
    resume_at: Option<Instant>,
}

impl Breaker {
    fn new() -> Self {
        Self {
            failures: 0,
            resume_at: None,
        }
    }

    fn is_open(&self) -> bool {
        self.resume_at.is_some_and(|at| Instant::now() < at)
    }

    fn record_success(&mut self) {
        self.failures = 0;
        self.resume_at = None;
    }

    fn record_failure(&mut self) {
        self.failures += 1;
        if self.failures >= 3 {
            let exponent = (self.failures - 3).min(5);
            let wait = Duration::from_secs(30 * 2u64.pow(exponent)).min(MAX_BACKOFF);
            self.resume_at = Some(Instant::now() + wait);
        }
    }
}

impl Worker {
    fn new(settings: AiSettings, catalog: Arc<Mutex<Catalog>>, notify: Notify) -> Self {
        Self {
            settings,
            catalog,
            notify,
            client: None,
            breaker: Breaker::new(),
        }
    }

    fn run(mut self, queue: Receiver<Job>) {
        let mut retry_at = Instant::now();
        loop {
            if self.client.is_none() && Instant::now() >= retry_at {
                self.connect();
                retry_at = Instant::now() + RETRY_AFTER_UNAVAILABLE;
            }
            match queue.recv_timeout(Duration::from_secs(5)) {
                Ok(job) => self.handle(job),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn connect(&mut self) {
        match resolve(&self.settings) {
            Ok((client, choice)) => {
                (self.notify)(Outcome::Ready {
                    endpoint: choice.base_url,
                    model: choice.model,
                });
                self.client = Some(client);
            }
            Err(reason) => (self.notify)(Outcome::Unavailable(reason)),
        }
    }

    fn handle(&mut self, job: Job) {
        if self.client.is_none() {
            self.refuse(&job, NOT_CONNECTED);
            return;
        }
        if self.breaker.is_open() {
            self.refuse(&job, PAUSED);
            return;
        }
        let result = match job {
            Job::Classify(request) if self.settings.classify => self.classify(request),
            Job::Narrate(request) if self.settings.narrate => self.narrate(request),
            Job::Explain(request) => self.explain(request),
            _ => return,
        };
        match result {
            Ok(outcome) => {
                self.breaker.record_success();
                (self.notify)(outcome);
            }
            Err(JobError::Rejected(reason)) => (self.notify)(Outcome::Rejected(reason)),
            Err(JobError::Failed(reason)) => {
                self.breaker.record_failure();
                (self.notify)(Outcome::Failed(reason));
            }
        }
    }

    /// The interface waits for narration and explanations, so those are always answered. Classify jobs are dropped here and asked again later by the sampler.
    fn refuse(&self, job: &Job, reason: &str) {
        if !matches!(job, Job::Classify(_)) {
            (self.notify)(Outcome::Failed(reason.to_string()));
        }
    }

    fn classify(&self, request: ClassifyRequest) -> Result<Outcome, JobError> {
        let client = self.client.as_ref().expect("checked before dispatch");
        let verified = match classify_with(client, &request) {
            Err(JobError::Rejected(reason)) => {
                let mut catalog = self.catalog.lock().unwrap_or_else(|p| p.into_inner());
                catalog.record_declined(&request.signature, client.model());
                let _ = catalog.save_learned();
                return Err(JobError::Rejected(reason));
            }
            other => other?,
        };
        let mut catalog = self.catalog.lock().unwrap_or_else(|p| p.into_inner());
        catalog.record_learned(
            &request.signature,
            &verified.name,
            verified.category,
            &verified.description,
            client.model(),
        );
        let _ = catalog.save_learned();
        Ok(Outcome::Classified {
            signature: request.signature,
            name: verified.name,
        })
    }

    fn narrate(&self, request: NarrateRequest) -> Result<Outcome, JobError> {
        let client = self.client.as_ref().expect("checked before dispatch");
        let (headline, tip) = narrate_with(client, &request.facts)?;
        Ok(Outcome::Narrated {
            situation: request.situation,
            headline,
            tip,
        })
    }

    fn explain(&self, request: ExplainRequest) -> Result<Outcome, JobError> {
        let client = self.client.as_ref().expect("checked before dispatch");
        let text = explain_with(client, &request.facts, &request.focus)?;
        Ok(Outcome::Explained {
            key: request.key,
            text,
        })
    }
}

pub enum JobError {
    Rejected(String),
    Failed(String),
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(reason) | Self::Failed(reason) => f.write_str(reason),
        }
    }
}

fn ask<T: serde::de::DeserializeOwned>(
    client: &ChatClient,
    prompt: &Prompt,
    schema_name: &str,
    schema: &Value,
    max_tokens: u32,
) -> Result<T, JobError> {
    client
        .chat_json(&JsonRequest {
            system: prompt.system,
            user: &prompt.user,
            schema_name,
            schema,
            max_tokens,
            temperature: 0.2,
        })
        .map_err(|e| JobError::Failed(e.to_string()))
}

/// Rewrites the situation in friendlier words. Fails with `Rejected` when the rewrite contains a number that is not in the facts.
pub fn narrate_with(
    client: &ChatClient,
    facts: &Facts,
) -> Result<(String, Option<String>), JobError> {
    let prompt = narrate_prompt(facts);
    let answer: NarrateAnswer = ask(client, &prompt, "gpu_summary", &narrate_schema(), 260)?;
    let headline = tidy_headline(&answer.headline);
    let tip = answer.tip.map(|t| tidy(&t, 160)).filter(|t| !t.is_empty());
    let combined = format!("{headline} {}", tip.as_deref().unwrap_or(""));
    if headline.is_empty() || !narrate::is_grounded(&combined, facts) {
        return Err(JobError::Rejected(format!(
            "the rewrite mentioned numbers that are not in the readings: {combined}"
        )));
    }
    Ok((headline, tip))
}

/// Explains one app. Same truthfulness check as [`narrate_with`].
pub fn explain_with(client: &ChatClient, facts: &Facts, focus: &str) -> Result<String, JobError> {
    let prompt = explain_prompt(facts, focus);
    let answer: ExplainAnswer = ask(client, &prompt, "app_explanation", &explain_schema(), 420)?;
    let text = tidy(&answer.explanation, 600);
    if text.is_empty() || !narrate::is_grounded(&text, facts) {
        return Err(JobError::Rejected(format!(
            "the explanation mentioned numbers that are not in the readings: {text}"
        )));
    }
    Ok(text)
}

/// Asks the model what one program is. Used by the background worker and by `gpulens setup`.
pub fn classify_with(
    client: &ChatClient,
    request: &ClassifyRequest,
) -> Result<VerifiedIdentity, JobError> {
    let prompt = classify_prompt(request);
    let answer: ClassifyAnswer = ask(client, &prompt, "program_identity", &classify_schema(), 220)?;
    validate_classification(answer, request)
        .ok_or_else(|| JobError::Rejected("the model was unsure about this program".into()))
}

pub struct Prompt {
    pub system: &'static str,
    pub user: String,
}

const CLASSIFY_SYSTEM: &str = "You identify Linux programs for a GPU monitor. Every process you are shown is already known to be holding the GPU, so never doubt that. Read the evidence in this order: the directory and the script path in the command line say what the program is; when the command line is only a generic entry point such as main.py, server.py or launch.py, or a bare interpreter, name the project that owns the directory. launcher_command_line, launcher_unit and the container fields say what started or packaged the process, never what the program is. Rules: name is the product's usual short name (at most 40 characters). description is one plain sentence of at most 140 characters, no jargon. category is one of ai, game, video, creative, browser, desktop, dev, system, other. confidence is high only when the directory, executable or script path clearly identifies the product, medium for a good guess, low when the evidence names only a launcher, a service unit, a container or a parent process; when low, use category other and the description 'Unrecognised program.' Never name a program after its launcher, its service unit, a container runtime or a parent process, and never invent product names.\nExamples:\nInput: {\"executable\":\"/usr/bin/ffmpeg\",\"command_line\":\"ffmpeg -i in.mp4 -c:v hevc_nvenc out.mp4\",\"directory\":\"/home/u\"}\nOutput: {\"name\":\"FFmpeg\",\"category\":\"video\",\"description\":\"Converts video using the GPU's hardware encoder.\",\"confidence\":\"high\"}\nInput: {\"executable\":\"~/.venv/bin/python3.12\",\"command_line\":\".venv/bin/python main.py --listen 127.0.0.1 --port 8190\",\"directory\":\"~/Dev/comfyui\",\"launcher_command_line\":\"bun /home/u/.bun/bin/omp\",\"launcher_unit\":\"omp-bridge.service\"}\nOutput: {\"name\":\"ComfyUI\",\"category\":\"ai\",\"description\":\"Node-based image generation server; keeps models loaded between runs.\",\"confidence\":\"high\"}\nInput: {\"executable\":\"/usr/bin/python3.12\",\"command_line\":\"python3.12 main.py --listen 0.0.0.0:8190\",\"launcher_unit\":\"omp-bridge.service\"}\nOutput: {\"name\":\"python3.12\",\"category\":\"other\",\"description\":\"Unrecognised program.\",\"confidence\":\"low\"}";

const NARRATE_SYSTEM: &str = "You narrate a GPU monitor for a gamer or hobbyist who does not know GPU jargon. Rewrite the current situation as one or two friendly, concrete sentences. Use ONLY the facts in the JSON: never invent apps, causes or advice. Prefer words over exact percentages (barely used, about half, nearly full) and quote memory sizes exactly as given. Name the app that matters most. Add a tip only when a finding suggests an action; otherwise leave the tip empty. No filler, no reassurance, no markdown.";

const EXPLAIN_SYSTEM: &str = "You explain to a non-expert why one program is using the graphics card, and whether closing it is likely to be safe. Use ONLY the facts in the JSON and general knowledge of what the named program does. Three sentences at most. Do not invent numbers. Do not use markdown.";

pub fn classify_prompt(request: &ClassifyRequest) -> Prompt {
    let user = json!({
        "executable": request.executable,
        "command_line": request.command_line,
        "directory": request.directory,
        "launcher_command_line": request.launcher,
        "launcher_unit": request.unit,
        "container": request.container,
        "container_id": request.container_id,
    })
    .to_string();
    Prompt {
        system: CLASSIFY_SYSTEM,
        user,
    }
}

pub fn narrate_prompt(facts: &Facts) -> Prompt {
    Prompt {
        system: NARRATE_SYSTEM,
        user: serde_json::to_string(facts).unwrap_or_default(),
    }
}

pub fn explain_prompt(facts: &Facts, focus: &str) -> Prompt {
    let user = json!({ "app_to_explain": focus, "gpu_state": facts }).to_string();
    Prompt {
        system: EXPLAIN_SYSTEM,
        user,
    }
}

fn classify_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "Short product name, at most 40 characters"},
            "category": {"type": "string", "enum": ["ai", "game", "video", "creative", "browser", "desktop", "dev", "system", "other"]},
            "description": {"type": "string", "description": "One plain sentence, at most 140 characters, saying what it does with the GPU"},
            "confidence": {"type": "string", "enum": ["high", "medium", "low"]}
        },
        "required": ["name", "category", "description", "confidence"],
        "additionalProperties": false
    })
}

fn narrate_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "headline": {"type": "string", "description": "One or two friendly sentences, at most 220 characters"},
            "tip": {"type": "string", "description": "Optional short advice, at most 120 characters, or an empty string"}
        },
        "required": ["headline", "tip"],
        "additionalProperties": false
    })
}

fn explain_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "explanation": {"type": "string", "description": "At most three plain sentences"}
        },
        "required": ["explanation"],
        "additionalProperties": false
    })
}

#[derive(Debug, Deserialize)]
struct ClassifyAnswer {
    name: String,
    category: String,
    description: String,
    confidence: String,
}

#[derive(Debug, Deserialize)]
struct NarrateAnswer {
    headline: String,
    #[serde(default)]
    tip: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExplainAnswer {
    explanation: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedIdentity {
    pub name: String,
    pub category: Category,
    pub description: String,
}

/// Accepts a classification only when the model was confident, the fields are sane, and the name describes the program rather than whatever launched it.
fn validate_classification(
    answer: ClassifyAnswer,
    request: &ClassifyRequest,
) -> Option<VerifiedIdentity> {
    if answer.confidence.trim().eq_ignore_ascii_case("low") {
        return None;
    }
    let name = tidy(&answer.name, 40);
    let description = tidy(&answer.description, 140);
    let category = Category::from_label(&answer.category)?;
    if name.is_empty() || description.is_empty() || name.contains('/') {
        return None;
    }
    if echoes_launcher(&name, request) {
        return None;
    }
    Some(VerifiedIdentity {
        name,
        category,
        description,
    })
}

/// Whether the name is only the launcher, the service unit or the packaging, which is how a `python main.py` in an `omp-bridge.service` cgroup once became "omp-bridge". A name that the directory, the executable or the command line supports is always allowed, so a program can be named after its own unit.
fn echoes_launcher(name: &str, request: &ClassifyRequest) -> bool {
    let wanted = crate::catalog::slug(name);
    if wanted.is_empty() {
        return true;
    }
    let evidence = [
        request.directory.as_deref(),
        Some(request.executable.as_str()),
        Some(request.command_line.as_str()),
    ]
    .into_iter()
    .flatten();
    if evidence
        .into_iter()
        .any(|text| crate::catalog::slug(text).contains(&wanted))
    {
        return false;
    }
    let unit_stem = request
        .unit
        .as_deref()
        .map(|unit| unit.split('.').next().unwrap_or(unit));
    let launcher = request
        .launcher
        .as_deref()
        .and_then(|line| line.split_whitespace().next());
    [unit_stem, launcher, request.container.as_deref()]
        .into_iter()
        .flatten()
        .any(|other| crate::catalog::slug(other) == wanted)
}

/// A headline has room for two sentences. Models ignore length hints, so keep the first two and replace spaced dashes with commas.
fn tidy_headline(text: &str) -> String {
    let plain = tidy(&text.replace(" \u{2014} ", ", "), 600);
    let mut kept = String::new();
    for (count, sentence) in plain.split_inclusive(". ").enumerate() {
        if count == 2 {
            break;
        }
        kept.push_str(sentence);
    }
    kept.trim().chars().take(240).collect()
}

/// Collapses whitespace and cuts to `max` characters.
fn tidy(text: &str, max: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max).collect()
}

const HIDDEN: &str = "<hidden>";

/// What the value after a flag or header must look like before it is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Nothing,
    Value,
    PortOrValue,
}

/// Hides anything in a command line that looks like a credential before it is shown to a model. Each argument is split on whitespace, so a quoted `bash -c "... --password x"` is scrubbed word by word and rejoined with single spaces.
pub fn scrub_command_line(args: &[String]) -> String {
    let mut pending = Pending::Nothing;
    let scrubbed: Vec<String> = args
        .iter()
        .map(|arg| scrub_arg(&mut pending, arg))
        .filter(|text| !text.is_empty())
        .collect();
    scrubbed.join(" ").chars().take(700).collect()
}

/// Scrubs one argument. A hidden value swallows the rest of its argument, so `--password hunter 2` does not leak the `2`.
fn scrub_arg(pending: &mut Pending, arg: &str) -> String {
    let words: Vec<&str> = arg.split_whitespace().collect();
    if words.is_empty() {
        return match std::mem::replace(pending, Pending::Nothing) {
            Pending::Nothing => String::new(),
            _ => HIDDEN.to_string(),
        };
    }
    let mut kept = Vec::with_capacity(words.len());
    for word in words {
        let (text, swallow_rest) = scrub_word(pending, word);
        kept.push(text);
        if swallow_rest {
            break;
        }
    }
    kept.join(" ").chars().take(160).collect()
}

/// Returns the scrubbed word and whether the rest of its argument must be dropped.
fn scrub_word(pending: &mut Pending, word: &str) -> (String, bool) {
    match std::mem::replace(pending, Pending::Nothing) {
        Pending::Nothing => {}
        Pending::Value if is_auth_scheme(word) => {
            *pending = Pending::Value;
            return (word.to_string(), false);
        }
        Pending::PortOrValue if word.chars().all(|c| c.is_ascii_digit()) => {
            return (word.to_string(), false);
        }
        Pending::Value | Pending::PortOrValue => return (HIDDEN.to_string(), true),
    }
    if is_auth_scheme(word) {
        *pending = Pending::Value;
        return (word.to_string(), false);
    }
    if let Some((flag, _)) = word.split_once('=')
        && looks_secret_name(&flag.to_ascii_lowercase())
    {
        return (format!("{flag}={HIDDEN}"), true);
    }
    if word.starts_with('-') && !word.contains('=') && looks_secret_name(&word.to_ascii_lowercase())
    {
        *pending = Pending::Value;
        return (word.to_string(), false);
    }
    if word == "-p" || word == "-P" {
        *pending = Pending::PortOrValue;
        return (word.to_string(), false);
    }
    if let Some(flag) = glued_password_flag(word) {
        return (format!("{flag}{HIDDEN}"), true);
    }
    if let Some((name, value)) = split_header(word)
        && looks_secret_name(&name.to_ascii_lowercase())
    {
        if value.is_empty() || is_auth_scheme(value) {
            *pending = Pending::Value;
            return (word.to_string(), false);
        }
        return (format!("{name}:{HIDDEN}"), true);
    }
    let linked = hide_url_credentials(word);
    if mentions_sensitive(&linked) {
        return match linked.split_once('=') {
            Some((flag, _)) => (format!("{flag}={HIDDEN}"), true),
            None => (HIDDEN.to_string(), false),
        };
    }
    if looks_like_token(word) {
        return (HIDDEN.to_string(), false);
    }
    (scrub_path(&linked), false)
}

fn is_auth_scheme(word: &str) -> bool {
    word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic")
}

/// `-p` or `-P` glued to a value that is not a port number, such as `-phunter2`.
fn glued_password_flag(word: &str) -> Option<&str> {
    let flag = word.get(..2)?;
    let value = &word[2..];
    let is_password_flag = matches!(flag, "-p" | "-P");
    (is_password_flag && !value.is_empty() && !value.chars().all(|c| c.is_ascii_digit()))
        .then_some(flag)
}

/// Splits `Name: value` (or `Name:value`) when `Name` is shaped like an HTTP header name.
fn split_header(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once(':')?;
    let starts_with_letter = name.chars().next()?.is_ascii_alphabetic();
    let well_formed = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    (starts_with_letter && well_formed).then_some((name, value))
}

/// Replaces the `user:password@` or `token@` part of every URL with `<hidden>`.
fn hide_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let after = &rest[at + 3..];
        out.push_str(&rest[..at + 3]);
        let authority_end = after.find(['/', '?', '#']).unwrap_or(after.len());
        match after[..authority_end].rfind('@') {
            Some(at_sign) => {
                out.push_str(HIDDEN);
                out.push('@');
                rest = &after[at_sign + 1..];
            }
            None => rest = after,
        }
    }
    out.push_str(rest);
    out
}

/// True when the text names something private: a secret word, a credential store, an SSH or GnuPG key, or a `.env` file.
fn mentions_sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "secret",
        "credential",
        "passwd",
        "password",
        ".ssh/",
        ".gnupg/",
        "id_rsa",
    ]
    .iter()
    .any(|word| lower.contains(word))
        || lower
            .split(['/', '='])
            .any(|part| part == ".env" || part.starts_with(".env."))
}

fn looks_secret_name(name: &str) -> bool {
    [
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api-key",
        "api_key",
        "key",
        "auth",
        "cookie",
        "credential",
    ]
    .iter()
    .any(|word| name.contains(word))
}

fn looks_like_token(arg: &str) -> bool {
    let candidate = arg.rsplit('=').next().unwrap_or(arg);
    candidate.len() >= 24
        && !candidate.contains('/')
        && !candidate.contains(' ')
        && candidate
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_+=.".contains(c))
        && candidate.chars().any(|c| c.is_ascii_digit())
        && candidate.chars().any(|c| c.is_ascii_alphabetic())
}

/// Replaces every `/home/<user>/` and `/Users/<user>/` in the text with `~/`, so the account name never reaches a model.
pub fn scrub_path(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((at, root)) = next_home_root(rest) {
        out.push_str(&rest[..at]);
        let after = &rest[at + root.len()..];
        let user_end = after
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(after.len());
        match after[user_end..].chars().next() {
            Some('/') if user_end > 0 => {
                out.push_str("~/");
                rest = &after[user_end + 1..];
            }
            None if user_end > 0 => {
                out.push('~');
                rest = "";
            }
            _ => {
                out.push_str(root);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn next_home_root(text: &str) -> Option<(usize, &'static str)> {
    ["/home/", "/Users/"]
        .into_iter()
        .filter_map(|root| text.find(root).map(|at| (at, root)))
        .min_by_key(|(at, _)| *at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn headlines_keep_two_sentences_and_lose_spaced_dashes() {
        let long = "The GPU is calm. Flaccy is the busiest app \u{2014} barely. Memory is mostly free. Everything is fine.";
        assert_eq!(
            tidy_headline(long),
            "The GPU is calm. Flaccy is the busiest app, barely."
        );
        assert_eq!(tidy_headline("One sentence only"), "One sentence only");
        assert!(tidy_headline(&"word ".repeat(200)).chars().count() <= 240);
    }

    #[test]
    fn scrub_hides_values_of_secret_flags() {
        let out = scrub_command_line(&args(&[
            "tool",
            "--token=abc123",
            "--password",
            "hunter2",
            "--port",
            "80",
        ]));
        assert_eq!(out, "tool --token=<hidden> --password <hidden> --port 80");
    }

    #[test]
    fn scrub_hides_long_opaque_strings_but_keeps_paths() {
        let out = scrub_command_line(&args(&[
            "run",
            "sk1234567890abcdefghijklmnop5",
            "/opt/app/bin/server",
        ]));
        assert_eq!(out, "run <hidden> /opt/app/bin/server");
    }

    #[test]
    fn scrub_shortens_home_directories() {
        let out = scrub_command_line(&args(&["python3", "/home/alice/Dev/x/main.py"]));
        assert_eq!(out, "python3 ~/Dev/x/main.py");
    }

    #[test]
    fn scrub_caps_the_total_length() {
        let long = vec!["a".repeat(100); 20];
        assert!(scrub_command_line(&long).chars().count() <= 700);
    }

    #[test]
    fn low_confidence_is_rejected() {
        let answer = ClassifyAnswer {
            name: "Thing".into(),
            category: "ai".into(),
            description: "Does things.".into(),
            confidence: "low".into(),
        };
        assert!(validate_classification(answer, &request()).is_none());
    }

    fn request() -> ClassifyRequest {
        ClassifyRequest {
            signature: "python3.12 /home/u/Dev/comfyui/main.py".into(),
            executable: "/usr/bin/python3.12".into(),
            command_line: "python3.12 main.py --listen 127.0.0.1 --port 8190".into(),
            directory: Some("/home/u/Dev/comfyui".into()),
            launcher: Some("bun /home/u/.bun/bin/omp __omp_worker_daemon_broker".into()),
            container: None,
            container_id: None,
            unit: None,
        }
    }

    #[test]
    fn good_classification_is_tidied() {
        let answer = ClassifyAnswer {
            name: "  Whisper \n server ".into(),
            category: "AI".into(),
            description: "Turns speech\ninto text.".into(),
            confidence: "high".into(),
        };
        let verified = validate_classification(answer, &request()).unwrap();
        assert_eq!(verified.name, "Whisper server");
        assert_eq!(verified.category, Category::Ai);
        assert_eq!(verified.description, "Turns speech into text.");
    }

    #[test]
    fn a_name_supported_by_its_folder_survives_a_matching_unit() {
        let mut request = request();
        request.unit = Some("comfyui.service".into());
        let answer = ClassifyAnswer {
            name: "ComfyUI".into(),
            category: "ai".into(),
            description: "Node-based image generation server.".into(),
            confidence: "high".into(),
        };
        assert!(validate_classification(answer, &request).is_some());
    }

    #[test]
    fn unknown_category_and_path_like_names_are_rejected() {
        let bad_category = ClassifyAnswer {
            name: "X".into(),
            category: "spaceship".into(),
            description: "d".into(),
            confidence: "high".into(),
        };
        assert!(validate_classification(bad_category, &request()).is_none());
        let path_name = ClassifyAnswer {
            name: "/usr/bin/x".into(),
            category: "other".into(),
            description: "d".into(),
            confidence: "high".into(),
        };
        assert!(validate_classification(path_name, &request()).is_none());
    }

    #[test]
    fn a_name_borrowed_from_the_launcher_is_rejected() {
        let mut launched_by_omp = request();
        launched_by_omp.unit = Some("omp-bridge.service".into());
        let borrowed = ClassifyAnswer {
            name: "omp-bridge".into(),
            category: "dev".into(),
            description: "A Python script running a local server.".into(),
            confidence: "high".into(),
        };
        assert!(validate_classification(borrowed, &launched_by_omp).is_none());

        let mut own_name = launched_by_omp.clone();
        own_name.executable = "/home/u/.local/bin/omp-bridge".into();
        let itself = ClassifyAnswer {
            name: "omp-bridge".into(),
            category: "dev".into(),
            description: "Runs coding agents for the phone app.".into(),
            confidence: "high".into(),
        };
        assert!(validate_classification(itself, &own_name).is_some());
    }

    #[test]
    fn breaker_opens_after_three_failures_and_closes_on_success() {
        let mut breaker = Breaker::new();
        breaker.record_failure();
        breaker.record_failure();
        assert!(!breaker.is_open());
        breaker.record_failure();
        assert!(breaker.is_open());
        breaker.record_success();
        assert!(!breaker.is_open());
    }

    #[test]
    fn classify_prompt_carries_the_evidence_as_json() {
        let mut request = request();
        request.unit = Some("comfyui.service".into());
        let prompt = classify_prompt(&request);
        let value: Value = serde_json::from_str(&prompt.user).unwrap();
        assert_eq!(value["directory"], "/home/u/Dev/comfyui");
        assert_eq!(value["launcher_unit"], "comfyui.service");
        assert_eq!(
            value["launcher_command_line"],
            "bun /home/u/.bun/bin/omp __omp_worker_daemon_broker"
        );
        assert_eq!(value["container"], Value::Null);
        assert_eq!(value["container_id"], Value::Null);
    }

    #[test]
    fn the_classifier_is_told_to_prefer_the_directory_over_the_launcher() {
        for phrase in ["directory", "launcher", "service unit"] {
            assert!(
                CLASSIFY_SYSTEM.contains(phrase),
                "the prompt never mentions {phrase}"
            );
        }
    }

    #[test]
    fn schemas_forbid_extra_properties() {
        for schema in [classify_schema(), narrate_schema(), explain_schema()] {
            assert_eq!(schema["additionalProperties"], false);
        }
    }

    fn collecting_worker() -> (Worker, Arc<Mutex<Vec<Outcome>>>) {
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&outcomes);
        let settings = AiSettings {
            base_url: None,
            model: None,
            api_key: None,
            timeout: Duration::from_secs(1),
            classify: true,
            narrate: true,
        };
        let worker = Worker::new(
            settings,
            Arc::new(Mutex::new(Catalog::empty())),
            Box::new(move |outcome: Outcome| sink.lock().unwrap().push(outcome)),
        );
        (worker, outcomes)
    }

    fn sample_facts() -> Facts {
        Facts {
            gpu: "RTX".into(),
            gpu_busy_percent: 0,
            memory_used: "1 GiB".into(),
            memory_total: "2 GiB".into(),
            memory_free: "1 GiB".into(),
            apps: Vec::new(),
            findings: Vec::new(),
        }
    }

    fn narrate_job() -> Job {
        Job::Narrate(NarrateRequest {
            situation: 7,
            facts: sample_facts(),
        })
    }

    fn explain_job() -> Job {
        Job::Explain(ExplainRequest {
            key: "zq-daemon".into(),
            facts: sample_facts(),
            focus: "zq-daemon".into(),
        })
    }

    fn classify_job() -> Job {
        Job::Classify(ClassifyRequest {
            signature: "zq-daemon".into(),
            executable: "/opt/acme/zq-daemon".into(),
            command_line: "zq-daemon --serve".into(),
            directory: Some("/srv/zq".into()),
            launcher: None,
            container: None,
            container_id: None,
            unit: None,
        })
    }

    #[test]
    fn narrate_is_answered_with_failure_when_not_connected() {
        let (mut worker, outcomes) = collecting_worker();
        worker.handle(narrate_job());
        assert_eq!(
            *outcomes.lock().unwrap(),
            vec![Outcome::Failed(NOT_CONNECTED.into())]
        );
    }

    #[test]
    fn explain_is_answered_with_failure_when_paused() {
        let (mut worker, outcomes) = collecting_worker();
        worker.client = Some(ChatClient::new(
            "http://127.0.0.1:9",
            "model",
            None,
            Duration::from_secs(1),
        ));
        for _ in 0..3 {
            worker.breaker.record_failure();
        }
        worker.handle(explain_job());
        assert_eq!(
            *outcomes.lock().unwrap(),
            vec![Outcome::Failed(PAUSED.into())]
        );
    }

    #[test]
    fn classify_is_dropped_silently_when_not_connected_or_paused() {
        let (mut worker, outcomes) = collecting_worker();
        worker.handle(classify_job());
        worker.client = Some(ChatClient::new(
            "http://127.0.0.1:9",
            "model",
            None,
            Duration::from_secs(1),
        ));
        for _ in 0..3 {
            worker.breaker.record_failure();
        }
        worker.handle(classify_job());
        assert!(outcomes.lock().unwrap().is_empty());
    }

    #[test]
    fn scrub_handles_each_case_in_the_table() {
        let cases: &[(&[&str], &str)] = &[
            (
                &["bash", "-c", "python serve.py --password hunter2"],
                "bash -c python serve.py --password <hidden>",
            ),
            (
                &["curl", "-H", "Authorization: Bearer abc"],
                "curl -H Authorization: Bearer <hidden>",
            ),
            (&["curl", "Bearer abc"], "curl Bearer <hidden>"),
            (
                &["curl", "-u", "Basic dXNlcjpwYXNz"],
                "curl -u Basic <hidden>",
            ),
            (
                &["curl", "-H", "X-Api-Key: abc"],
                "curl -H X-Api-Key: <hidden>",
            ),
            (
                &["curl", "-H", "Cookie: session=abc; theme=dark"],
                "curl -H Cookie: <hidden>",
            ),
            (
                &["git", "clone", "https://user:pass@host/repo.git"],
                "git clone https://<hidden>@host/repo.git",
            ),
            (
                &["tool", "--url=https://admin:hunter2@example.com/x"],
                "tool --url=https://<hidden>@example.com/x",
            ),
            (
                &["git", "fetch", "ssh://token123@host"],
                "git fetch ssh://<hidden>@host",
            ),
            (&["psql", "-p", "5432"], "psql -p 5432"),
            (&["psql", "-p", "hunter2"], "psql -p <hidden>"),
            (&["psql", "-phunter2"], "psql -p<hidden>"),
            (&["psql", "-P", "hunter2"], "psql -P <hidden>"),
            (&["psql", "-P5432"], "psql -P5432"),
            (
                &["tool", "--config=/home/alice/.env"],
                "tool --config=<hidden>",
            ),
            (
                &["cp", "/home/alice/.ssh/id_ed25519", "/tmp/x"],
                "cp <hidden> /tmp/x",
            ),
            (
                &["tool", "--identity=~/.gnupg/keys"],
                "tool --identity=<hidden>",
            ),
            (&["tool", "/srv/Secrets/app.conf"], "tool <hidden>"),
            (
                &["tool", "--input=/home/alice/Dev/x.py"],
                "tool --input=~/Dev/x.py",
            ),
            (
                &["python3", "/Users/alice/proj/main.py"],
                "python3 ~/proj/main.py",
            ),
            (
                &["tool", "--password", "hunter 2"],
                "tool --password <hidden>",
            ),
            (&["tool", "--token=abc123"], "tool --token=<hidden>"),
        ];
        for (input, expected) in cases {
            assert_eq!(scrub_command_line(&args(input)), *expected, "{input:?}");
        }
    }

    #[test]
    fn scrub_keeps_plain_arguments_and_caps_their_length() {
        assert_eq!(
            scrub_command_line(&args(&["ffmpeg", "-i", "in.mp4", "-c:v", "hevc_nvenc"])),
            "ffmpeg -i in.mp4 -c:v hevc_nvenc"
        );
        let long = "x".repeat(200);
        let out = scrub_command_line(&args(&["tool", long.as_str()]));
        assert_eq!(out, format!("tool {}", "x".repeat(160)));
    }

    #[test]
    fn scrub_path_shortens_every_home_directory() {
        assert_eq!(scrub_path("/home/alice/Dev/x"), "~/Dev/x");
        assert_eq!(scrub_path("/home/alice/a and /Users/bob/b"), "~/a and ~/b");
        assert_eq!(scrub_path("/home/alice"), "~");
        assert_eq!(scrub_path("/home//x"), "/home//x");
        assert_eq!(scrub_path("/opt/acme/zq-daemon"), "/opt/acme/zq-daemon");
    }
}
