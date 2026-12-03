# Changelog

All notable changes to gpulens are listed here. The format follows [Keep a Changelog](https://keepachangelog.com), and versions follow [Semantic Versioning](https://semver.org).

## [Unreleased]

### Added
- Model servers under llama-swap are named after their model: the `name` and `description` the model has in the llama-swap config, matched by served model name or port. vLLM and SGLang workers, which rename themselves, are traced to the launcher that holds their arguments.
- Read each process's working directory and show it, and add `identity_source`, `cwd`, `parent_pid` and `parent` to `snapshot --json` (additive, the schema stays 1).
- Name the working directory in the detail pane and mark identities the AI helper learned.
- Cover more local AI servers with built-in rules, including a ComfyUI server started from its own folder with a bare `main.py`.

### Changed
- vLLM and SGLang servers outside llama-swap are named after the model they serve (`vLLM · Qwen3-8B`) instead of only the engine, the way llama.cpp servers already were. A served model name (`--served-model-name`, `--alias`) now wins over the model file, `-hf` repositories are understood, and split files (`-00001-of-00003`) and `-GGUF` repository suffixes no longer show in the name.
- Name a program launched as a bare `main.py` from its own folder, instead of letting every `python main.py` share one identity.
- Give the AI helper the working directory, the launcher command line and the container id, and tell it that the launcher, the unit and the container say what started a program, never what it is.
- Reject an answer that merely echoes the launcher, its systemd unit or the container runtime.

### Fixed
- Two servers whose model names share their first 28 characters are no longer merged into one row; the name is shortened for display only.
- Show a ComfyUI server started from its own folder as ComfyUI rather than `omp-bridge`: the learned cache keyed it by script name alone, and the classifier had only the launcher's systemd unit to go on.
- Drop learned cache v1 answers keyed by a script name alone on upgrade, so affected programs are named again from their own folder.

## [0.1.2] - 2026-10-18

### Changed
- The headline rewrite is now off by default (`narrate = true` turns it on). It woke the model whenever the situation changed, which on a busy desktop kept it loaded in video memory.

### Fixed
- A program the model could not identify was asked about again every five minutes forever. It is now remembered and retried after a week.

## [0.1.1] - 2026-10-18

### Changed
- A highlight resting on the top row now stays on whatever is first, so the list stays pinned to its top when the order changes or you change the sort. Move down once and the highlight follows that app again.

## [0.1.0] - 2026-10-17

First public release.

### Added
- Interactive terminal interface that groups GPU processes into apps, with a plain-language headline, GPU-time and video-memory bars, a per-app table, a stacked history chart, a detail pane and a hardware strip.
- NVIDIA support through NVML, loaded at run time so the binary starts on any machine and explains what is missing.
- Rules for about a hundred common programs, Steam game names, and container and systemd unit detection.
- Optional local language-model helper (llama.cpp, llama-swap, Ollama, LM Studio, vLLM): names unfamiliar programs once, rewrites the headline, and explains an app on request. Rewrites are rejected if they contain numbers that are not in the readings, and command lines are scrubbed before they reach a model.
- A calm layer: smoothed readings, steady row order, debounced state labels, bars that glide between samples, and exited apps that fade out instead of vanishing. `calm = false` and `animate = false` turn it off.
- Safe stop action with confirmation, refusing desktop and system apps, other users' processes and reused process ids.
- `gpulens snapshot` (text and JSON), `setup`, `doctor`, shell completions and a scripted `--demo` GPU.
- Colour, 256-colour, 16-colour, no-colour and ASCII rendering; layouts from 60×14 to wide, including a square window.

### Known limits
- Only NVIDIA on Linux, and only verified on one machine and one GPU.
- Multi-GPU, MIG, vGPU, containers and non-llama.cpp model servers are handled in code and tests but have not been run on real setups.
- If one GPU fails to read, updates stop for all GPUs.
- Unified-memory systems are not specially handled.

[0.1.2]: https://github.com/guitaripod/gpulens/releases/tag/0.1.2
[0.1.1]: https://github.com/guitaripod/gpulens/releases/tag/0.1.1
[0.1.0]: https://github.com/guitaripod/gpulens/releases/tag/0.1.0
