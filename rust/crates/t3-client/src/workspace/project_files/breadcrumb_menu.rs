//! FileBreadcrumbs.tsx's folder contents menu: filePath.ts `fileBreadcrumbChildren`,
//! `fileBreadcrumbParent` and `isListableHostFolder`, the rows `BreadcrumbMenuContent` shows for
//! its entries query, and that query (`useProjectEntriesQuery` with a directory).
use futures::{FutureExt, future::LocalBoxFuture};
use t3_contracts::{
    base_schemas::{TrimmedNonEmptyString, TrimmedString},
    project::{ProjectEntry, ProjectEntryKind, ProjectListEntriesInput, ProjectListEntriesResult},
    rpc::WsProjectsListEntriesRpc,
};

use super::{
    CANNOT_READ_HOST_FILES, NOT_CONNECTED, ProjectFiles,
    preview::is_host_path,
    problem,
    tree::{Problem, UNABLE_TO_LOAD_FOLDER, compare_names},
};
use crate::{platform::Platform, rpc::RpcEndpoint, types::EnvironmentId};

/// An entry directly inside the menu's folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BreadcrumbChild {
    pub path: String,
    pub label: String,
    pub directory: bool,
    pub ignored: bool,
}

/// `fileBreadcrumbChildren`: the folder's direct entries, folders first, then by name.
pub fn file_breadcrumb_children(entries: &[ProjectEntry], directory: &str) -> Vec<BreadcrumbChild> {
    let prefix = if directory.is_empty() {
        String::new()
    } else {
        format!("{directory}/")
    };
    let mut children: Vec<BreadcrumbChild> = entries
        .iter()
        .filter_map(|entry| {
            let label = entry.path.0.strip_prefix(&prefix)?;
            (!label.is_empty() && !label.contains('/')).then(|| BreadcrumbChild {
                path: entry.path.0.clone(),
                label: label.to_owned(),
                directory: entry.kind == ProjectEntryKind::Directory,
                ignored: entry.ignored.flatten() == Some(true),
            })
        })
        .collect();
    children.sort_by(|left, right| {
        right
            .directory
            .cmp(&left.directory)
            .then_with(|| compare_names(&left.label, &right.label))
    });
    children
}

/// `fileBreadcrumbParent`: `None` at the workspace root.
pub fn file_breadcrumb_parent(directory: &str) -> Option<String> {
    if directory.is_empty() {
        return None;
    }
    Some(
        directory
            .rfind('/')
            .map_or(String::new(), |at| directory[..at].to_owned()),
    )
}

/// `isListableHostFolder`: a host path other than a bare `\\server` share name.
pub fn is_listable_host_folder(path: &str) -> bool {
    let bare_share = path
        .strip_prefix("\\\\")
        .is_some_and(|rest| !rest.is_empty() && !rest.contains(['\\', '/']));
    is_host_path(path) && !bare_share
}

/// `pathLabel`: the last segment, or the project for the root.
pub fn path_label(path: &str, project_name: &str) -> String {
    match path.rsplit('/').next() {
        Some(label) if !label.is_empty() => label.to_owned(),
        _ => project_name.to_owned(),
    }
}

/// What `useProjectEntriesQuery` holds for the menu's folder.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FolderEntries {
    pub data: Option<ProjectListEntriesResult>,
    pub error: Option<Problem>,
    pub pending: bool,
}

/// A row of `BreadcrumbMenuContent`, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderMenuRow {
    /// "Back to {label}".
    Back {
        parent: String,
        label: String,
    },
    /// "Loading folder…" while the first read runs.
    Loading,
    /// "Retry loading folder" after a first read failed.
    Retry,
    /// "This folder is no longer available."
    Unavailable,
    /// "This folder is empty.", or the partial index's message when `partial`.
    Empty {
        partial: bool,
    },
    Entry(BreadcrumbChild),
    /// "Refresh failed. Retry" under entries a later read could not refresh.
    RefreshFailed,
    /// "Some workspace entries are not shown."
    Truncated,
}

/// The menu for `directory`, opened from the crumb at `root`.
pub fn folder_menu_rows(
    entries: &FolderEntries,
    directory: &str,
    root: &str,
    project_name: &str,
) -> Vec<FolderMenuRow> {
    let mut rows = Vec::new();
    let truncated = entries.data.as_ref().is_some_and(|data| data.truncated);
    if let Some(parent) = file_breadcrumb_parent(directory)
        && directory != root
        && (root.is_empty() || parent == root || parent.starts_with(&format!("{root}/")))
    {
        rows.push(FolderMenuRow::Back {
            label: path_label(&parent, project_name),
            parent,
        });
    }
    match &entries.data {
        None if entries.pending => rows.push(FolderMenuRow::Loading),
        None if entries.error.is_some() => rows.push(FolderMenuRow::Retry),
        None => rows.push(FolderMenuRow::Unavailable),
        Some(data) => {
            let children = file_breadcrumb_children(&data.entries, directory);
            if children.is_empty() {
                rows.push(FolderMenuRow::Empty { partial: truncated });
            }
            rows.extend(children.into_iter().map(FolderMenuRow::Entry));
        }
    }
    if entries.error.is_some() && entries.data.is_some() {
        rows.push(FolderMenuRow::RefreshFailed);
    }
    if truncated {
        rows.push(FolderMenuRow::Truncated);
    }
    rows
}

impl<P: Platform + Clone + 'static> ProjectFiles<P> {
    /// `projects.listEntries` for one folder, with the index's `truncated` flag.
    pub fn folder_entries(
        &self,
        environment: &EnvironmentId,
        cwd: &str,
        directory: &str,
    ) -> LocalBoxFuture<'static, Result<ProjectListEntriesResult, Problem>> {
        let access = self.read_access(environment);
        let endpoint = self.endpoint(environment);
        let cwd = cwd.to_owned();
        let directory = directory.to_owned();
        async move {
            if !access.allowed {
                return Err(match access.error {
                    Some(error) => Problem::client(&error),
                    None => Problem::client(CANNOT_READ_HOST_FILES),
                });
            }
            let endpoint = endpoint.ok_or_else(|| Problem::client(NOT_CONNECTED))?;
            endpoint
                .call::<WsProjectsListEntriesRpc>(ProjectListEntriesInput {
                    cwd: TrimmedNonEmptyString(cwd),
                    directory_path: Some(Some(TrimmedString(directory))),
                })
                .await
                .map_err(|error| problem(&error, UNABLE_TO_LOAD_FOLDER))
        }
        .boxed_local()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, directory: bool) -> ProjectEntry {
        ProjectEntry {
            path: TrimmedNonEmptyString(path.into()),
            kind: if directory {
                ProjectEntryKind::Directory
            } else {
                ProjectEntryKind::File
            },
            ignored: (path == "src/target").then_some(Some(true)),
        }
    }

    fn data(entries: Vec<ProjectEntry>, truncated: bool) -> Option<ProjectListEntriesResult> {
        Some(ProjectListEntriesResult { entries, truncated })
    }

    #[test]
    fn children_are_direct_folders_first_then_natural_names() {
        let entries = [
            entry("src/b10.rs", false),
            entry("src/b2.rs", false),
            entry("src/target", true),
            entry("src/lib", true),
            entry("src/lib/deep.rs", false),
            entry("srcs/other.rs", false),
            entry("README.md", false),
        ];
        let children = file_breadcrumb_children(&entries, "src");
        assert_eq!(
            children
                .iter()
                .map(|c| c.label.as_str())
                .collect::<Vec<_>>(),
            ["lib", "target", "b2.rs", "b10.rs"]
        );
        assert!(children[1].ignored && children[1].directory);
        assert_eq!(
            file_breadcrumb_children(&entries, "")
                .iter()
                .map(|c| c.path.as_str())
                .collect::<Vec<_>>(),
            ["README.md"]
        );
    }

    #[test]
    fn parents_labels_and_listable_host_folders() {
        assert_eq!(file_breadcrumb_parent(""), None);
        assert_eq!(file_breadcrumb_parent("src").as_deref(), Some(""));
        assert_eq!(file_breadcrumb_parent("src/lib").as_deref(), Some("src"));
        assert_eq!(path_label("", "Proj"), "Proj");
        assert_eq!(path_label("src/lib", "Proj"), "lib");
        assert!(is_listable_host_folder("/home/me"));
        assert!(is_listable_host_folder("\\\\server\\share"));
        assert!(!is_listable_host_folder("\\\\server"));
        assert!(!is_listable_host_folder("src"));
    }

    #[test]
    fn menu_rows_follow_the_query_states() {
        use FolderMenuRow::*;
        let rows = |entries: FolderEntries, directory: &str, root: &str| {
            folder_menu_rows(&entries, directory, root, "Proj")
        };
        let pending = FolderEntries {
            pending: true,
            ..Default::default()
        };
        assert_eq!(rows(pending, "src", "src"), [Loading]);
        let failed = FolderEntries {
            error: Some(Problem::client(UNABLE_TO_LOAD_FOLDER)),
            ..Default::default()
        };
        assert_eq!(rows(failed.clone(), "src", "src"), [Retry]);
        // A retry in flight shows the spinner again, as the query is pending with no data.
        assert_eq!(
            rows(
                FolderEntries {
                    pending: true,
                    ..failed
                },
                "src",
                "src"
            ),
            [Loading]
        );
        assert_eq!(rows(FolderEntries::default(), "src", "src"), [Unavailable]);
        let empty = FolderEntries {
            data: data(vec![], false),
            ..Default::default()
        };
        assert_eq!(rows(empty, "src", "src"), [Empty { partial: false }]);
        let partial = FolderEntries {
            data: data(vec![entry("other/a.rs", false)], true),
            ..Default::default()
        };
        assert_eq!(
            rows(partial, "src/lib", "src"),
            [
                Back {
                    parent: "src".into(),
                    label: "src".into()
                },
                Empty { partial: true },
                Truncated
            ]
        );
        let stale = FolderEntries {
            data: data(vec![entry("src/a.rs", false)], true),
            error: Some(Problem::client(UNABLE_TO_LOAD_FOLDER)),
            pending: false,
        };
        let listed = rows(stale, "src", "");
        assert_eq!(
            listed,
            [
                Back {
                    parent: String::new(),
                    label: "Proj".into()
                },
                Entry(BreadcrumbChild {
                    path: "src/a.rs".into(),
                    label: "a.rs".into(),
                    directory: false,
                    ignored: false
                }),
                RefreshFailed,
                Truncated
            ]
        );
        // The menu never walks above the crumb it was opened from.
        let inside = FolderEntries {
            data: data(vec![], false),
            ..Default::default()
        };
        assert!(!rows(inside.clone(), "src", "src").contains(&Back {
            parent: String::new(),
            label: "Proj".into()
        }));
        assert!(
            rows(inside, "srcs/x", "src")
                .iter()
                .all(|row| !matches!(row, Back { .. }))
        );
    }
}
