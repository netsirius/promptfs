//! The error every fallible function in the server returns, before it becomes an HTTP status.

use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServerError {
    /// The server's own clone is missing or broken: an operator problem, never the caller's.
    #[error("cannot open the bare repository at {}", path.display())]
    RepoUnavailable {
        path: PathBuf,
        #[source]
        cause: git2::Error,
    },
    /// Covers bare names too (`main`, `v1.2.0`): under the contract they name nothing. A 4xx.
    #[error(
        "ref {git_ref} does not name a branch, tag or commit — write `heads/<name>`, \
         `tags/<name>` or a full commit SHA"
    )]
    RefNotFound { git_ref: String },
    /// A path that is absent at that commit, or that names a directory. A 4xx.
    #[error("no file at {path} in commit {commit}")]
    FileNotFound { path: String, commit: git2::Oid },
    /// Anything else libgit2 reports: a corrupt object database, an I/O failure. A 5xx.
    #[error(transparent)]
    Git(#[from] git2::Error),
}
