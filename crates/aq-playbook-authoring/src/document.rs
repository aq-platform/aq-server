//! The built-in delivery source (spec 0016 §8) of a build without the scoped
//! library: a slow pass authors its saved text.
use crate::{Server, SourceRecord, author_missed, ensure_builtin};

/// The source's text is empty (or unreadable): there is nothing to author.
async fn no_document<S: Server>(s: &S, record: &SourceRecord) -> bool {
    crate::source::markdown(s, record)
        .await
        .map_or(true, |(markdown, _)| markdown.trim().is_empty())
}

/// A pass of the slow catch-up ([`crate::serve`]): authors the document of
/// `record` unless its newest run was already for the document as it is (a
/// missed save is caught up). The engine may not be open yet; that is only
/// logged, and the next pass tries again.
pub async fn catch_up<S: Server>(s: &S, record: &SourceRecord) {
    if ensure_builtin(s.as_ref(), record).await.is_err()
        || cfg!(feature = "scoped_playbooks")
        || no_document(s, record).await
    {
        return;
    }
    if let Err(error) = author_missed(s, &record.id).await {
        tracing::info!(source = %record.id, %error, "the document is not authored yet");
    }
}
