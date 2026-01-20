use std::path::Path;

use rand::seq::SliceRandom;
use rand::SeedableRng;
use rand::rngs::StdRng;
use sha2::Digest;
use sha2::Sha256;

use crate::git_info::get_git_repo_root;
use codex_protocol::ThreadId;

pub(crate) struct CuContext {
    pub(crate) id: String,
    pub(crate) title: String,
}

impl CuContext {
    pub(crate) fn new(conversation_id: ThreadId, cwd: &Path) -> Self {
        let id = generate_cu_id(conversation_id);
        let title = generate_cu_title(cwd);
        Self { id, title }
    }
}

fn generate_cu_id(conversation_id: ThreadId) -> String {
    let seed = seed_from_thread_id(conversation_id);
    let mut rng = StdRng::from_seed(seed);
    let mut words = WORDS.to_vec();
    words.shuffle(&mut rng);
    format!("{}-{}-{}", words[0], words[1], words[2])
}

fn seed_from_thread_id(conversation_id: ThreadId) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(conversation_id.to_string().as_bytes());
    hasher.finalize().into()
}

fn generate_cu_title(cwd: &Path) -> String {
    if let Some(repo_root) = get_git_repo_root(cwd) {
        if let Some(name) = repo_root.file_name() {
            let name = name.to_string_lossy();
            if !name.trim().is_empty() {
                return format!("Codex session: {name}");
            }
        }
    }
    let fallback = cwd
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "codex".into());
    format!("Codex session: {fallback}")
}

const WORDS: &[&str] = &[
    "amber",
    "azure",
    "bloom",
    "bright",
    "brisk",
    "calm",
    "canyon",
    "cinder",
    "cobalt",
    "cosmic",
    "crisp",
    "dawn",
    "drift",
    "echo",
    "ember",
    "fable",
    "forge",
    "frost",
    "gale",
    "glow",
    "harbor",
    "haven",
    "hollow",
    "ivory",
    "juniper",
    "keen",
    "lagoon",
    "lunar",
    "meadow",
    "mist",
    "moss",
    "neon",
    "oak",
    "opal",
    "orbit",
    "pearl",
    "pine",
    "prism",
    "quiet",
    "rapid",
    "ridge",
    "river",
    "rune",
    "sage",
    "shadow",
    "silver",
    "sky",
    "skylark",
    "spark",
    "stone",
    "storm",
    "swift",
    "tide",
    "torch",
    "trail",
    "umber",
    "vivid",
    "wander",
    "whisper",
    "wild",
    "willow",
    "wish",
    "yonder",
    "zenith",
];
