use super::*;
use crate::delivered_ancestry::{MIGRATIONS, migration};

impl Session<'_> {
    async fn migration_catalog(&self, head: &str) -> GitHubResult<BTreeMap<String, u32>> {
        #[derive(Deserialize)]
        struct Entry {
            path: String,
        }
        let head = commit_sha(head)?;
        let path = format!("/contents/{}", MIGRATIONS.trim_end_matches('/'));
        let entries: GitHubResult<Vec<Entry>> = self
            .call(ApiRequest::new(Method::GET, &path).query(&[("ref", head)]))
            .await;
        let entries = match entries {
            Err(GitHubApiError::NotFound) => {
                // Confirm that the token can read contents at this commit.
                // GitHub also returns 404 for an inaccessible repository.
                self.call::<Value>(
                    ApiRequest::new(Method::GET, "/contents").query(&[("ref", head)]),
                )
                .await?;
                return Ok(BTreeMap::new());
            }
            other => other?,
        };
        if entries.len() >= 1_000 {
            return Err(GitHubApiError::Protocol(
                "incomplete migration catalog".into(),
            ));
        }
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                let (number, _) = migration(entry.path.as_bytes())?;
                Some((entry.path, number))
            })
            .collect())
    }

    /// As in renumber-migrations.py, compare the PR's additions since the
    /// merge base against the order in the current base branch.
    pub(super) async fn migration_order(
        &self,
        head: &str,
        base: &str,
    ) -> GitHubResult<Option<MergeOutcome>> {
        let branch = self.migration_catalog(head).await?;
        if branch.is_empty() || head == base {
            return Ok(None);
        }
        let main = self.migration_catalog(base).await?;
        #[derive(Deserialize)]
        struct Comparison {
            merge_base_commit: crate::policy::CommitOid,
        }
        let compare = format!("/compare/{base}...{head}");
        let comparison: Comparison = self
            .call(ApiRequest::new(Method::GET, &compare).query(&[("per_page", "1")]))
            .await?;
        let merge_base = comparison.merge_base_commit.sha;
        let ancestor;
        let original = if merge_base == base {
            &main
        } else if merge_base == head {
            return Ok(None);
        } else {
            ancestor = self.migration_catalog(&merge_base).await?;
            &ancestor
        };
        let mut next = main.values().copied().max().unwrap_or(0) + 1;
        for (path, number) in branch {
            if original.contains_key(&path) {
                continue;
            }
            if number != next {
                return Ok(Some(MergeOutcome::MigrationOrderConflict {
                    message: format!(
                        "{path} has migration {number:04}; expected {next:04} after {base}"
                    ),
                }));
            }
            next += 1;
        }
        Ok(None)
    }
}
