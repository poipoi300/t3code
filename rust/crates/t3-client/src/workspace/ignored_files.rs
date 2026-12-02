use t3_contracts::{
    environment::ExecutionEnvironmentCapabilities,
    project::{ProjectIgnoredFile, ProjectListIgnoredFilesInput},
};

pub const COPIED_FILES_MAX_COUNT: usize = 200;
pub const COPYABLE_FILE_MAX_BYTES: u64 = 1024 * 1024;
pub const INVALID_COPY_PATH: &str = "Path must be relative to the project.";

pub fn request(
    cwd: &str,
    query: &str,
    capabilities: &ExecutionEnvironmentCapabilities,
) -> Option<ProjectListIgnoredFilesInput> {
    if capabilities.ignored_file_listing != Some(true) {
        return None;
    }
    let query = crate::view_logic::JsTrim::js_trim(query);
    let mut length = 0;
    let query = (capabilities.ignored_file_search == Some(true) && !query.is_empty()).then(|| {
        t3_contracts::base_schemas::TrimmedString(
            query
                .chars()
                .take_while(|character| {
                    length += character.len_utf16();
                    length <= 256
                })
                .collect(),
        )
    });
    Some(ProjectListIgnoredFilesInput {
        cwd: t3_contracts::base_schemas::TrimmedNonEmptyString(cwd.into()),
        query,
    })
}

const JS_LINE_TERMINATORS: [char; 4] = ['\r', '\n', '\u{2028}', '\u{2029}'];

pub(crate) fn is_project_relative_copy_path(path: &str, windows: bool) -> bool {
    !path.contains(['\\', '\0'])
        && !matches!(path.as_bytes(), [drive, b':', rest @ ..]
            if drive.is_ascii_alphabetic() && (windows || rest.starts_with(b"/")))
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

pub fn is_default_copied_file(path: &str) -> bool {
    if !is_project_relative_copy_path(path, false) {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(name, ".env" | ".envrc" | ".dev.vars")
        || name
            .strip_prefix(".env.")
            .is_some_and(|suffix| !suffix.is_empty() && !suffix.contains(JS_LINE_TERMINATORS))
}

pub(crate) fn is_copyable(file: &ProjectIgnoredFile, windows: bool) -> bool {
    file.byte_length <= COPYABLE_FILE_MAX_BYTES
        && is_project_relative_copy_path(&file.path.0, windows)
}

#[derive(Default)]
pub struct FileSelection {
    files: Vec<ProjectIgnoredFile>,
    windows: bool,
}
impl FileSelection {
    pub fn new(windows: bool) -> Self {
        Self {
            windows,
            ..Self::default()
        }
    }

    pub fn files(&self) -> &[ProjectIgnoredFile] {
        &self.files
    }
    pub fn defaults(files: &[ProjectIgnoredFile], windows: bool) -> Self {
        let mut selected = Self::new(windows);
        for file in files
            .iter()
            .filter(|file| is_default_copied_file(&file.path.0))
        {
            selected.select(file, true);
        }
        selected
    }
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|file| file.byte_length).sum()
    }
    pub fn contains(&self, path: &str) -> bool {
        self.files.iter().any(|file| file.path.0 == path)
    }
    pub fn select(&mut self, file: &ProjectIgnoredFile, checked: bool) {
        if !checked {
            self.files.retain(|selected| selected.path != file.path);
            return;
        }
        if self.files.len() >= COPIED_FILES_MAX_COUNT || !is_copyable(file, self.windows) {
            return;
        }
        if let Some(selected) = self
            .files
            .iter_mut()
            .find(|selected| selected.path == file.path)
        {
            *selected = file.clone();
        } else {
            self.files.push(file.clone());
        }
    }
    pub fn toggle_shown(&mut self, files: &[ProjectIgnoredFile]) {
        let copyable = files
            .iter()
            .filter(|file| is_copyable(file, self.windows))
            .collect::<Vec<_>>();
        let all = copyable.iter().all(|file| self.contains(&file.path.0));
        for file in copyable {
            self.select(file, !all);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(path: &str, byte_length: u64) -> ProjectIgnoredFile {
        serde_json::from_value(json!({"path":path,"byteLength":byte_length})).unwrap()
    }

    #[test]
    fn ignored_file_requests_require_listing_and_only_search_when_supported() {
        let mut capabilities: ExecutionEnvironmentCapabilities =
            serde_json::from_value(json!({"ignoredFileSearch":true})).unwrap();
        assert!(request("/repo", "needle", &capabilities).is_none());
        capabilities.ignored_file_listing = Some(true);
        assert_eq!(
            request("/repo", "needle", &capabilities)
                .unwrap()
                .query
                .unwrap()
                .0,
            "needle"
        );
        capabilities.ignored_file_search = Some(false);
        assert!(
            request("/repo", "needle", &capabilities)
                .unwrap()
                .query
                .is_none()
        );
    }

    #[test]
    fn selection_limits_count_and_file_size() {
        let mut selection = FileSelection::default();
        selection.select(&file("max", COPYABLE_FILE_MAX_BYTES), true);
        selection.select(&file("over", COPYABLE_FILE_MAX_BYTES + 1), true);
        assert!(selection.contains("max"));
        assert!(!selection.contains("over"));
        for index in 1..COPIED_FILES_MAX_COUNT {
            selection.select(&file(&format!("file-{index}"), 1), true);
        }
        selection.select(&file("extra", 1), true);
        assert_eq!(selection.files().len(), COPIED_FILES_MAX_COUNT);
        assert!(!selection.contains("extra"));
    }

    #[test]
    fn malformed_paths_can_never_be_selected() {
        let mut selection = FileSelection::default();
        selection.select(&file("/tmp/config", 5), true);
        selection.toggle_shown(&[file("a/../private", 5), file("confined", 5)]);
        assert_eq!(selection.files().len(), 1);
        assert!(selection.contains("confined"));
    }

    #[test]
    fn posix_ignored_selection_accepts_literal_colons_and_rejects_absolute_drive_paths() {
        let mut selected =
            FileSelection::defaults(&[file("x:y/.env", 1), file("X:/outside/.env", 1)], false);
        selected.select(&file("a:b", 1), true);
        assert!(selected.contains("x:y/.env"));
        assert!(selected.contains("a:b"));
        assert!(!selected.contains("X:/outside/.env"));
    }

    #[test]
    fn defaults_match_env_names_and_reject_paths_outside_the_project() {
        for path in [
            ".env",
            "nested/.env.local",
            "nested/.dev.vars",
            ".envrc",
            "x:y/.env",
        ] {
            assert!(is_default_copied_file(path), "{path:?}");
        }
        for path in [
            ".env.",
            ".env.\nx",
            ".env.\rx",
            ".env.\u{2028}x",
            ".env.\u{2029}x",
            "../../x/.env",
            "/x/.env",
            "C:/x/.env",
            "x\0/.env",
            "x//.env",
            "x\\y/.env",
        ] {
            assert!(!is_default_copied_file(path), "{path:?}");
        }
    }
}
