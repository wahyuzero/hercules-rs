# hercules-rs (`oxidized_hercules`)

Pure safe-Rust port of the deterministic core of [`test-zeus-ai/testzeus-hercules`](https://github.com/test-zeus-ai/testzeus-hercules) (`v1.0.1`).

> **Scope & Status**  
> This crate ports the deterministic configuration, sanitization, URL/SSRF security, JSONPath engine, Gherkin/PRD planning, healing classification, JUnit/Markdown reporting, and scheduler/orchestrator logic into pure safe Rust (`#![forbid(unsafe_code)]`), exposed both as a library (`src/lib.rs`) and a CLI command dispatcher (`src/main.rs`). Live browser automation (Playwright), LLM network gateways, telemetry, and web dashboard services are out of scope.
>
> *Note: Upstream `testzeus-hercules` has moved to `v2.0.x` with a redesigned engine and test format. `main` preserves this `v1.0.1` core port while an effort to catch up with `v2` is currently being explored separately.*

## Crate Layout

| Module | Purpose |
|---|---|
| `utils` | Redaction, URL/SSRF guards, path confinement, JSONPath engine, Python-compatible JSON, Gherkin, JUnit helpers |
| `config` | Environment, file, and CLI configuration manager |
| `core` | Agent config types, registries, invariants, memory/YAML loaders, mobile/extra-tool helpers |
| `prompts` | Default system and mobile prompt templates |
| `intelligence` | PRD normalization, OpenAPI importer, test planning, coverage matrix |
| `healing` | Selector store, failure classifier, healing proposal builders |
| `reporting` | JUnit XML parser and Markdown report formatter |
| `orchestrator` | Pure suite resolution, monitor scheduler, run/code-scan helpers |
| `cli_scripts` | Deterministic standalone CLI script subcommands |

## Building & Testing

Requires Rust `1.85+` (edition 2021):

```bash
cargo check --all-targets
cargo test
```

## Attribution & License

- **Original Architecture & Upstream Project:** [TestZeus Inc.](https://testzeus.com) — created by **Shriyansh Agnihotri** and **Robin Gupta** (`test-zeus-ai/testzeus-hercules`, licensed under GNU AGPLv3).
- **Rust Port (`oxidized_hercules`):** Wahyu Febri ([@wahyuzero](https://github.com/wahyuzero)).

Licensed under the **GNU Affero General Public License v3.0 (AGPL-3.0-only)** — see [LICENSE](./LICENSE).
