#![forbid(unsafe_code)]
//! Port of `testzeus_hercules/healing/*` — the self-healing layer.
//!
//! Modules:
//! - [`selector_store`] — persistent cross-run selector memory
//!   (`selector_store.py`): a JSON-file store written atomically (tmp file +
//!   rename) with a bounded flush cadence, hit/failure counters and stale
//!   entry pruning.
//! - [`failure_classifier`] — heuristic failure classification
//!   (`failure_classifier.py`): all signal pattern tables ported verbatim as
//!   case-insensitive `fancy-regex` patterns, priority-ordered category
//!   resolution and network-log boosting.
//! - [`heal_proposer`] — heal proposal generation (`heal_proposer.py`) from
//!   the selector store, live alternatives or an injected LLM.
//!
//! Live browser and network services are abstracted behind traits.

pub mod failure_classifier;
pub mod heal_proposer;
pub mod selector_store;

pub use failure_classifier::{
    classify_case, classify_case_value, classify_failure, classify_failure_with_context,
    format_classification_markdown, resolve_network_log_path, FailureClassification,
    CATEGORY_CONTRACT_VIOLATION, CATEGORY_ENVIRONMENT, CATEGORY_PRIORITY, CATEGORY_PRODUCT_BUG,
    CATEGORY_TEST_FRAGILITY, CATEGORY_UNCLASSIFIED, MAX_CONFIDENCE, MIN_CONFIDENCE,
    NETWORK_TAIL_LINES, UNCLASSIFIED_CONFIDENCE,
};
pub use heal_proposer::{
    format_proposal_markdown, has_suspect_selector_syntax, locator_string, parse_llm_selectors,
    propose_from_alternatives_value, propose_from_store, propose_with_llm, HealLlm, HealProposal,
    ALTERNATIVE_CONFIDENCE, BASIS_ALTERNATIVE_SELECTORS, BASIS_LLM, BASIS_SELECTOR_STORE,
    LLM_CONFIDENCE, PAGE_TEXT_LIMIT, SELECTOR_KIND_PREFERENCE, STORE_BASE_CONFIDENCE,
    STORE_FAILURE_CONFIDENCE_STEP, STORE_MAX_CONFIDENCE,
};
pub use selector_store::{
    get_default_store_note, selector_store_cycle, with_default_store, EventCallback, SelectorStore,
    FAILURES_PRUNE_THRESHOLD, META_KEYS,
};
