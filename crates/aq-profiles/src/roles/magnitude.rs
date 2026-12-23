//! OpenCode's local inventory carries engine-qualified Magnitude names alongside
//! existing Ollama tags. Reserve aliases too, before legacy tag normalization.
pub fn reserved(model: &str) -> bool {
    let lowercase = model.to_ascii_lowercase();
    let bare = lowercase.trim_start_matches("ollama/");
    bare.starts_with("magnitude/") || bare.starts_with("hf:magnitudedev/")
}

/// The worker forwards only this canonical namespace to its local Magnitude
/// socket. Match the inventory wire bound and reject ambiguous path segments.
pub fn valid(model: &str) -> bool {
    model.len() <= 256
        && model
            .strip_prefix("magnitude/hf:magnitudedev/")
            .is_some_and(|path| {
                path.split('/').all(|part| {
                    !matches!(part, "" | "." | "..")
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                })
            })
}
