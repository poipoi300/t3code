crate::string_id!(ComposerContextId);

pub type ComposerContextKind = crate::base_schemas::TrimmedNonEmptyString;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct ImageContextRecordVersion;
impl TryFrom<u64> for ImageContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<ImageContextRecordVersion> for u64 {
    fn from(_: ImageContextRecordVersion) -> Self {
        1
    }
}

pub type ContextLabel = String;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ImageContextRecordKind {
    #[serde(rename = "image")]
    Image,
}

pub type ContextAttachmentId = crate::base_schemas::TrimmedNonEmptyString;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageContextRecord {
    pub version: ImageContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: ImageContextRecordKind,
    pub attachment_id: ContextAttachmentId,
    pub name: crate::base_schemas::TrimmedNonEmptyString,
    pub mime_type: crate::base_schemas::TrimmedNonEmptyString,
    pub size_bytes: crate::base_schemas::NonNegativeInt,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct FileContextRecordVersion;
impl TryFrom<u64> for FileContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<FileContextRecordVersion> for u64 {
    fn from(_: FileContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FileContextRecordKind {
    #[serde(rename = "file")]
    File,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileContextRecord {
    pub version: FileContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: FileContextRecordKind,
    pub attachment_id: ContextAttachmentId,
    pub name: crate::base_schemas::TrimmedNonEmptyString,
    pub mime_type: crate::base_schemas::TrimmedNonEmptyString,
    pub size_bytes: crate::base_schemas::NonNegativeInt,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct TerminalContextRecordVersion;
impl TryFrom<u64> for TerminalContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<TerminalContextRecordVersion> for u64 {
    fn from(_: TerminalContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TerminalContextRecordKind {
    #[serde(rename = "terminal")]
    Terminal,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalContextRecordFields {
    pub version: TerminalContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: TerminalContextRecordKind,
    pub terminal_id: crate::base_schemas::TrimmedNonEmptyString,
    pub terminal_label: crate::base_schemas::TrimmedNonEmptyString,
    pub line_start: crate::base_schemas::NonNegativeInt,
    pub line_end: crate::base_schemas::NonNegativeInt,
    pub text: String,
}
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", try_from = "TerminalContextRecordFields")]
pub struct TerminalContextRecord {
    pub version: TerminalContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: TerminalContextRecordKind,
    pub terminal_id: crate::base_schemas::TrimmedNonEmptyString,
    pub terminal_label: crate::base_schemas::TrimmedNonEmptyString,
    pub line_start: crate::base_schemas::NonNegativeInt,
    pub line_end: crate::base_schemas::NonNegativeInt,
    pub text: String,
}
impl TryFrom<TerminalContextRecordFields> for TerminalContextRecord {
    type Error = &'static str;
    fn try_from(fields: TerminalContextRecordFields) -> Result<Self, Self::Error> {
        if !(fields.line_end >= fields.line_start) {
            return Err("reversed context range");
        }
        Ok(Self {
            version: fields.version,
            context_id: fields.context_id,
            label: fields.label,
            kind: fields.kind,
            terminal_id: fields.terminal_id,
            terminal_label: fields.terminal_label,
            line_start: fields.line_start,
            line_end: fields.line_end,
            text: fields.text,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct ElementContextRecordVersion;
impl TryFrom<u64> for ElementContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<ElementContextRecordVersion> for u64 {
    fn from(_: ElementContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ElementContextRecordKind {
    #[serde(rename = "element")]
    Element,
}

pub type ShortString = String;

pub type NullableShortString = Option<ShortString>;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElementContextSource {
    #[serde(with = "crate::wire::nullable")]
    pub function_name: NullableShortString,
    #[serde(with = "crate::wire::nullable")]
    pub file_name: NullableShortString,
    #[serde(with = "crate::wire::nullable")]
    pub line_number: Option<crate::base_schemas::NonNegativeInt>,
    #[serde(with = "crate::wire::nullable")]
    pub column_number: Option<crate::base_schemas::NonNegativeInt>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElementContextRecord {
    pub version: ElementContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: ElementContextRecordKind,
    pub page_url: ShortString,
    #[serde(with = "crate::wire::nullable")]
    pub page_title: NullableShortString,
    pub tag_name: crate::base_schemas::TrimmedNonEmptyString,
    #[serde(with = "crate::wire::nullable")]
    pub selector: NullableShortString,
    pub html_preview: String,
    #[serde(with = "crate::wire::nullable")]
    pub component_name: NullableShortString,
    #[serde(with = "crate::wire::nullable")]
    pub source: Option<ElementContextSource>,
    pub styles: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct PreviewAnnotationContextRecordVersion;
impl TryFrom<u64> for PreviewAnnotationContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<PreviewAnnotationContextRecordVersion> for u64 {
    fn from(_: PreviewAnnotationContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PreviewAnnotationContextRecordKind {
    #[serde(rename = "preview-annotation")]
    PreviewAnnotation,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElementContextDetails {
    pub page_url: ShortString,
    #[serde(with = "crate::wire::nullable")]
    pub page_title: NullableShortString,
    pub tag_name: crate::base_schemas::TrimmedNonEmptyString,
    #[serde(with = "crate::wire::nullable")]
    pub selector: NullableShortString,
    pub html_preview: String,
    #[serde(with = "crate::wire::nullable")]
    pub component_name: NullableShortString,
    #[serde(with = "crate::wire::nullable")]
    pub source: Option<ElementContextSource>,
    pub styles: String,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewAnnotationContextRecordStyleChangeDetails {
    pub target_id: ShortString,
    #[serde(with = "crate::wire::nullable")]
    pub selector: NullableShortString,
    pub property: ShortString,
    pub previous_value: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewAnnotationContextRecord {
    pub version: PreviewAnnotationContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: PreviewAnnotationContextRecordKind,
    pub annotation_id: ShortString,
    pub page_url: ShortString,
    #[serde(with = "crate::wire::nullable")]
    pub page_title: NullableShortString,
    pub comment: String,
    pub target_summary: ShortString,
    pub style_changes: Vec<ShortString>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub elements: Option<Vec<ElementContextDetails>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub element_ids: Option<Vec<ShortString>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub region_count: Option<crate::base_schemas::NonNegativeInt>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub stroke_count: Option<crate::base_schemas::NonNegativeInt>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub style_change_details: Option<Vec<PreviewAnnotationContextRecordStyleChangeDetails>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub screenshot_context_id: Option<ComposerContextId>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct ReviewCommentContextRecordVersion;
impl TryFrom<u64> for ReviewCommentContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<ReviewCommentContextRecordVersion> for u64 {
    fn from(_: ReviewCommentContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReviewCommentContextRecordKind {
    #[serde(rename = "review-comment")]
    ReviewComment,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PullRequestContextMetadataState {
    #[serde(rename = "open")]
    Open,
    #[serde(rename = "closed")]
    Closed,
    #[serde(rename = "merged")]
    Merged,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestContextMetadata {
    pub number: crate::base_schemas::PositiveInt,
    pub title: ShortString,
    pub url: ShortString,
    pub head_branch: ShortString,
    pub base_branch: ShortString,
    pub state: PullRequestContextMetadataState,
    pub is_draft: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewCommentContextRecordFields {
    pub version: ReviewCommentContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: ReviewCommentContextRecordKind,
    pub section_id: crate::base_schemas::TrimmedNonEmptyString,
    pub section_title: ShortString,
    pub file_path: crate::base_schemas::TrimmedNonEmptyString,
    pub start_index: crate::base_schemas::NonNegativeInt,
    pub end_index: crate::base_schemas::NonNegativeInt,
    pub range_label: ShortString,
    pub text: String,
    pub diff: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub fence_language: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub pull_request: Option<PullRequestContextMetadata>,
}
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(
    rename_all = "camelCase",
    try_from = "ReviewCommentContextRecordFields"
)]
pub struct ReviewCommentContextRecord {
    pub version: ReviewCommentContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: ReviewCommentContextRecordKind,
    pub section_id: crate::base_schemas::TrimmedNonEmptyString,
    pub section_title: ShortString,
    pub file_path: crate::base_schemas::TrimmedNonEmptyString,
    pub start_index: crate::base_schemas::NonNegativeInt,
    pub end_index: crate::base_schemas::NonNegativeInt,
    pub range_label: ShortString,
    pub text: String,
    pub diff: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub fence_language: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::optional"
    )]
    pub pull_request: Option<PullRequestContextMetadata>,
}
impl TryFrom<ReviewCommentContextRecordFields> for ReviewCommentContextRecord {
    type Error = &'static str;
    fn try_from(fields: ReviewCommentContextRecordFields) -> Result<Self, Self::Error> {
        if !(fields.end_index >= fields.start_index) {
            return Err("reversed context range");
        }
        Ok(Self {
            version: fields.version,
            context_id: fields.context_id,
            label: fields.label,
            kind: fields.kind,
            section_id: fields.section_id,
            section_title: fields.section_title,
            file_path: fields.file_path,
            start_index: fields.start_index,
            end_index: fields.end_index,
            range_label: fields.range_label,
            text: fields.text,
            diff: fields.diff,
            fence_language: fields.fence_language,
            pull_request: fields.pull_request,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct MentionContextRecordVersion;
impl TryFrom<u64> for MentionContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<MentionContextRecordVersion> for u64 {
    fn from(_: MentionContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MentionContextRecordKind {
    #[serde(rename = "mention")]
    Mention,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MentionContextRecord {
    pub version: MentionContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: MentionContextRecordKind,
    pub path: crate::base_schemas::TrimmedNonEmptyString,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct SkillContextRecordVersion;
impl TryFrom<u64> for SkillContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<SkillContextRecordVersion> for u64 {
    fn from(_: SkillContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SkillContextRecordKind {
    #[serde(rename = "skill")]
    Skill,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillContextRecord {
    pub version: SkillContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: SkillContextRecordKind,
    pub name: crate::base_schemas::TrimmedNonEmptyString,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct ThreadContextRecordVersion;
impl TryFrom<u64> for ThreadContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<ThreadContextRecordVersion> for u64 {
    fn from(_: ThreadContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ThreadContextRecordKind {
    #[serde(rename = "thread")]
    Thread,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadContextRecord {
    pub version: ThreadContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: ThreadContextRecordKind,
    pub environment_id: crate::base_schemas::EnvironmentId,
    pub thread_id: crate::base_schemas::ThreadId,
    pub title: ContextLabel,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct EnvironmentContextRecordVersion;
impl TryFrom<u64> for EnvironmentContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<EnvironmentContextRecordVersion> for u64 {
    fn from(_: EnvironmentContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EnvironmentContextRecordKind {
    #[serde(rename = "environment")]
    Environment,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentContextRecord {
    pub version: EnvironmentContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: EnvironmentContextRecordKind,
    pub environment_id: crate::base_schemas::EnvironmentId,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct ResponseContextRecordVersion;
impl TryFrom<u64> for ResponseContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<ResponseContextRecordVersion> for u64 {
    fn from(_: ResponseContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ResponseContextRecordKind {
    #[serde(rename = "response")]
    Response,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseContextRecordSubagents {
    pub thread_id: crate::base_schemas::ThreadId,
    pub title: ContextLabel,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::double_option"
    )]
    pub environment_id: Option<Option<crate::base_schemas::EnvironmentId>>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseContextRecord {
    pub version: ResponseContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: ResponseContextRecordKind,
    pub citation: crate::assistant_citations::AssistantCitation,
    pub item_id: crate::base_schemas::TurnItemId,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::double_option"
    )]
    pub subagents: Option<Option<Vec<ResponseContextRecordSubagents>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct UnknownContextRecordVersion;
impl TryFrom<u64> for UnknownContextRecordVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<UnknownContextRecordVersion> for u64 {
    fn from(_: UnknownContextRecordVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnknownContextRecord {
    pub version: UnknownContextRecordVersion,
    pub context_id: ComposerContextId,
    pub label: ContextLabel,
    pub kind: UnknownComposerContextKind,
    #[serde(deserialize_with = "deserialize_unknown_payload")]
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum ComposerContextRecord {
    Image(ImageContextRecord),
    File(FileContextRecord),
    Terminal(TerminalContextRecord),
    Element(ElementContextRecord),
    PreviewAnnotation(PreviewAnnotationContextRecord),
    ReviewComment(ReviewCommentContextRecord),
    Mention(MentionContextRecord),
    Skill(SkillContextRecord),
    Thread(ThreadContextRecord),
    Environment(EnvironmentContextRecord),
    Response(ResponseContextRecord),
    Unknown(UnknownContextRecord),
}

crate::string_id!(ComposerContextReferenceId);

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestMessageAttribution {
    pub guest_message_id: crate::base_schemas::GuestMessageId,
    pub name: crate::base_schemas::TrimmedNonEmptyString,
    pub text: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::double_option"
    )]
    pub share_id: Option<Option<crate::base_schemas::GuestShareId>>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum KnownComposerContextRecord {
    Image(ImageContextRecord),
    File(FileContextRecord),
    Terminal(TerminalContextRecord),
    Element(ElementContextRecord),
    PreviewAnnotation(PreviewAnnotationContextRecord),
    ReviewComment(ReviewCommentContextRecord),
    Mention(MentionContextRecord),
    Skill(SkillContextRecord),
    Thread(ThreadContextRecord),
    Environment(EnvironmentContextRecord),
    Response(ResponseContextRecord),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct OrchestrationMessageContextVersion;
impl TryFrom<u64> for OrchestrationMessageContextVersion {
    type Error = &'static str;
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(Self)
        } else {
            Err("unexpected literal")
        }
    }
}
impl From<OrchestrationMessageContextVersion> for u64 {
    fn from(_: OrchestrationMessageContextVersion) -> Self {
        1
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrchestrationMessageContext {
    pub version: OrchestrationMessageContextVersion,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::wire::double_option"
    )]
    pub guest: Option<Option<GuestMessageAttribution>>,
    #[serde(deserialize_with = "deserialize_message_records")]
    pub records: Vec<ComposerContextRecord>,
}

pub const COMPOSER_CONTEXT_MAX_RECORDS: usize = 200;
pub const COMPOSER_CONTEXT_LABEL_MAX_CHARS: usize = 200;
pub const COMPOSER_CONTEXT_TERMINAL_TEXT_MAX_CHARS: usize = 64_000;
pub const COMPOSER_CONTEXT_REVIEW_TEXT_MAX_CHARS: usize = 16_000;
pub const COMPOSER_CONTEXT_REVIEW_DIFF_MAX_CHARS: usize = 32_000;
pub const COMPOSER_CONTEXT_KINDS: &[&str] = &[
    "image",
    "file",
    "terminal",
    "element",
    "preview-annotation",
    "review-comment",
    "mention",
    "skill",
    "thread",
    "environment",
    "response",
];

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "ComposerContextKind", into = "ComposerContextKind")]
pub struct UnknownComposerContextKind(pub ComposerContextKind);

impl TryFrom<ComposerContextKind> for UnknownComposerContextKind {
    type Error = &'static str;
    fn try_from(kind: ComposerContextKind) -> Result<Self, Self::Error> {
        let value = kind.0.as_str();
        if value.is_empty()
            || value.len() > 40
            || !value.as_bytes()[0].is_ascii_lowercase()
            || !value
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || COMPOSER_CONTEXT_KINDS.contains(&value)
        {
            return Err("expected an unknown context kind");
        }
        Ok(Self(kind))
    }
}
impl From<UnknownComposerContextKind> for ComposerContextKind {
    fn from(kind: UnknownComposerContextKind) -> Self {
        kind.0
    }
}

/// `Schema.Int` is a safe integer.
fn safe_integer(value: u64) -> bool {
    value < (1 << 53)
}

/// `isMaxLength`: UTF-16 code units, which never outnumber the bytes.
fn fits(value: &str, max: usize) -> bool {
    value.len() <= max || value.encode_utf16().nth(max).is_none()
}

/// `ShortString`.
fn short(value: &str) -> bool {
    fits(value, 2_048)
}

fn name(value: &crate::base_schemas::TrimmedNonEmptyString) -> bool {
    fits(&value.0, 255)
}

fn attachment(id: &str, file: &str, mime: &str) -> bool {
    crate::wire::normalize_id("ComposerContextId", id).is_ok() && fits(file, 255) && fits(mime, 100)
}

/// `ElementContextDetails`, which an element record and an annotation's elements both carry.
fn element(
    page_url: &str,
    tag_name: &crate::base_schemas::TrimmedNonEmptyString,
    [page_title, selector, component_name]: [&NullableShortString; 3],
    source: &Option<ElementContextSource>,
    [html_preview, styles]: [&str; 2],
) -> bool {
    let nullable = |value: &NullableShortString| value.as_deref().is_none_or(short);
    short(page_url)
        && name(tag_name)
        && [page_title, selector, component_name]
            .into_iter()
            .all(nullable)
        && source.as_ref().is_none_or(|source| {
            nullable(&source.function_name)
                && nullable(&source.file_name)
                && source.line_number.is_none_or(safe_integer)
                && source.column_number.is_none_or(safe_integer)
        })
        && fits(html_preview, 8_000)
        && fits(styles, 8_000)
}

fn preview(record: &PreviewAnnotationContextRecord) -> bool {
    short(&record.annotation_id)
        && short(&record.page_url)
        && record.page_title.as_deref().is_none_or(short)
        && fits(&record.comment, 8_000)
        && short(&record.target_summary)
        && record.style_changes.len() <= 200
        && record.style_changes.iter().all(|change| short(change))
        && record.elements.as_ref().is_none_or(|elements| {
            elements.len() <= 50
                && elements.iter().all(|details| {
                    element(
                        &details.page_url,
                        &details.tag_name,
                        [
                            &details.page_title,
                            &details.selector,
                            &details.component_name,
                        ],
                        &details.source,
                        [&details.html_preview, &details.styles],
                    )
                })
        })
        && record
            .element_ids
            .as_ref()
            .is_none_or(|ids| ids.len() <= 50 && ids.iter().all(|id| short(id)))
        && record.region_count.is_none_or(safe_integer)
        && record.stroke_count.is_none_or(safe_integer)
        && record.style_change_details.as_ref().is_none_or(|changes| {
            changes.len() <= 200
                && changes.iter().all(|change| {
                    short(&change.target_id)
                        && change.selector.as_deref().is_none_or(short)
                        && short(&change.property)
                        && fits(&change.previous_value, 8_000)
                        && fits(&change.value, 8_000)
                })
        })
}

impl ComposerContextRecord {
    fn label(&self) -> &str {
        match self {
            Self::Image(record) => &record.label,
            Self::File(record) => &record.label,
            Self::Terminal(record) => &record.label,
            Self::Element(record) => &record.label,
            Self::PreviewAnnotation(record) => &record.label,
            Self::ReviewComment(record) => &record.label,
            Self::Mention(record) => &record.label,
            Self::Skill(record) => &record.label,
            Self::Thread(record) => &record.label,
            Self::Environment(record) => &record.label,
            Self::Response(record) => &record.label,
            Self::Unknown(record) => &record.label,
        }
    }

    /// Whether every length, count and integer is within the TypeScript schema's limit. Decoding
    /// does not check these: a caller that takes records from an untrusted source does. The
    /// context id, and an unknown record's kind and payload, are checked by decoding itself.
    pub fn within_contract_limits(&self) -> bool {
        use crate::assistant_citations::{
            ASSISTANT_CITATION_CONTEXT_LENGTH, ASSISTANT_CITATION_MAX_COMMENT_LENGTH,
            ASSISTANT_CITATION_MAX_ID_LENGTH, ASSISTANT_CITATION_MAX_TEXT_LENGTH,
        };
        let label = |value: &str| fits(value, COMPOSER_CONTEXT_LABEL_MAX_CHARS);
        label(self.label())
            && match self {
                Self::Image(record) => {
                    attachment(&record.attachment_id.0, &record.name.0, &record.mime_type.0)
                        && safe_integer(record.size_bytes)
                }
                Self::File(record) => {
                    attachment(&record.attachment_id.0, &record.name.0, &record.mime_type.0)
                        && safe_integer(record.size_bytes)
                }
                Self::Terminal(record) => {
                    name(&record.terminal_id)
                        && name(&record.terminal_label)
                        && safe_integer(record.line_start)
                        && safe_integer(record.line_end)
                        && fits(&record.text, COMPOSER_CONTEXT_TERMINAL_TEXT_MAX_CHARS)
                }
                Self::Element(record) => element(
                    &record.page_url,
                    &record.tag_name,
                    [&record.page_title, &record.selector, &record.component_name],
                    &record.source,
                    [&record.html_preview, &record.styles],
                ),
                Self::PreviewAnnotation(record) => preview(record),
                Self::ReviewComment(record) => {
                    name(&record.section_id)
                        && short(&record.section_title)
                        && short(&record.file_path.0)
                        && safe_integer(record.start_index)
                        && safe_integer(record.end_index)
                        && short(&record.range_label)
                        && fits(&record.text, COMPOSER_CONTEXT_REVIEW_TEXT_MAX_CHARS)
                        && fits(&record.diff, COMPOSER_CONTEXT_REVIEW_DIFF_MAX_CHARS)
                        && record
                            .fence_language
                            .as_deref()
                            .is_none_or(|language| fits(language, 64))
                        && record.pull_request.as_ref().is_none_or(|pull_request| {
                            pull_request.number >= 1
                                && safe_integer(pull_request.number)
                                && short(&pull_request.title)
                                && short(&pull_request.url)
                                && short(&pull_request.head_branch)
                                && short(&pull_request.base_branch)
                        })
                }
                Self::Mention(record) => short(&record.path.0),
                Self::Skill(record) => name(&record.name),
                Self::Thread(record) => label(&record.title),
                Self::Environment(_) | Self::Unknown(_) => true,
                Self::Response(record) => {
                    let citation = &record.citation;
                    let id = |value: &str| fits(value, ASSISTANT_CITATION_MAX_ID_LENGTH);
                    id(&citation.environment_id.0)
                        && id(&citation.thread_id.0)
                        && id(&citation.message_id.0)
                        && fits(&citation.text, ASSISTANT_CITATION_MAX_TEXT_LENGTH)
                        && citation.comment.as_ref().is_none_or(|comment| {
                            comment.as_deref().is_none_or(|comment| {
                                fits(comment, ASSISTANT_CITATION_MAX_COMMENT_LENGTH)
                            })
                        })
                        && safe_integer(citation.start)
                        && safe_integer(citation.end)
                        && fits(&citation.prefix, ASSISTANT_CITATION_CONTEXT_LENGTH)
                        && fits(&citation.suffix, ASSISTANT_CITATION_CONTEXT_LENGTH)
                        && record.subagents.as_ref().is_none_or(|subagents| {
                            subagents.as_ref().is_none_or(|subagents| {
                                subagents.len() <= 20
                                    && subagents.iter().all(|subagent| label(&subagent.title))
                            })
                        })
                }
            }
    }

    /// The record's `kind`.
    pub fn kind(&self) -> &str {
        match self {
            Self::Image(_) => "image",
            Self::File(_) => "file",
            Self::Terminal(_) => "terminal",
            Self::Element(_) => "element",
            Self::PreviewAnnotation(_) => "preview-annotation",
            Self::ReviewComment(_) => "review-comment",
            Self::Mention(_) => "mention",
            Self::Skill(_) => "skill",
            Self::Thread(_) => "thread",
            Self::Environment(_) => "environment",
            Self::Response(_) => "response",
            Self::Unknown(record) => &record.kind.0.0,
        }
    }

    pub fn context_id(&self) -> &ComposerContextId {
        match self {
            Self::Image(record) => &record.context_id,
            Self::File(record) => &record.context_id,
            Self::Terminal(record) => &record.context_id,
            Self::Element(record) => &record.context_id,
            Self::PreviewAnnotation(record) => &record.context_id,
            Self::ReviewComment(record) => &record.context_id,
            Self::Mention(record) => &record.context_id,
            Self::Skill(record) => &record.context_id,
            Self::Thread(record) => &record.context_id,
            Self::Environment(record) => &record.context_id,
            Self::Response(record) => &record.context_id,
            Self::Unknown(record) => &record.context_id,
        }
    }
}

/// A records array of at most `COMPOSER_CONTEXT_MAX_RECORDS` entries, each read as a `T` and
/// kept as what `keep` makes of it. It stops at the first entry past the limit, so a longer array
/// is never built.
fn deserialize_bounded_records<'de, D, T, R>(
    deserializer: D,
    keep: fn(T) -> Option<R>,
) -> Result<Vec<R>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct Bounded<T, R>(fn(T) -> Option<R>);
    impl<'de, T: serde::Deserialize<'de>, R> serde::de::Visitor<'de> for Bounded<T, R> {
        type Value = Vec<R>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an array of context records")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<Self::Value, A::Error> {
            let mut records = Vec::new();
            for _ in 0..COMPOSER_CONTEXT_MAX_RECORDS {
                let Some(entry) = sequence.next_element::<T>()? else {
                    return Ok(records);
                };
                records.extend((self.0)(entry));
            }
            if sequence.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom("too many context records"));
            }
            Ok(records)
        }
    }
    deserializer.deserialize_seq(Bounded(keep))
}

/// The most bytes an unknown record's payload can take without its whitespace: 64,000 UTF-16
/// units, each written as a `\\uXXXX` escape at worst.
const UNKNOWN_PAYLOAD_MAX_BYTES: usize = 64_000 * 6;

/// Whether `json` is longer than `limit` bytes, not counting the whitespace between its tokens.
fn compact_len_exceeds(json: &str, limit: usize) -> bool {
    let (mut length, mut string, mut escaped) = (0, false, false);
    for byte in json.bytes() {
        if string {
            string = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
        } else if byte.is_ascii_whitespace() {
            continue;
        } else {
            string = byte == b'"';
        }
        length += 1;
        if length > limit {
            return true;
        }
    }
    false
}

/// One record, read as the kind it names. Unlike the untagged `Deserialize`, nothing is buffered:
/// a field the record does not have is skipped without being built.
fn record_from_json(json: &str) -> serde_json::Result<ComposerContextRecord> {
    use ComposerContextRecord as Record;
    #[derive(serde::Deserialize)]
    struct Tag<'a> {
        #[serde(borrow)]
        kind: std::borrow::Cow<'a, str>,
    }
    #[derive(serde::Deserialize)]
    struct Payload<'a> {
        #[serde(borrow)]
        payload: &'a serde_json::value::RawValue,
    }
    fn read<'a, T: serde::Deserialize<'a>>(
        json: &'a str,
        wrap: fn(T) -> ComposerContextRecord,
    ) -> serde_json::Result<ComposerContextRecord> {
        serde_json::from_str(json).map(wrap)
    }
    match serde_json::from_str::<Tag<'_>>(json)?.kind.as_ref() {
        "image" => read(json, Record::Image),
        "file" => read(json, Record::File),
        "terminal" => read(json, Record::Terminal),
        "element" => read(json, Record::Element),
        "preview-annotation" => read(json, Record::PreviewAnnotation),
        "review-comment" => read(json, Record::ReviewComment),
        "mention" => read(json, Record::Mention),
        "skill" => read(json, Record::Skill),
        "thread" => read(json, Record::Thread),
        "environment" => read(json, Record::Environment),
        "response" => read(json, Record::Response),
        _ => {
            let payload = serde_json::from_str::<Payload<'_>>(json)?.payload;
            if compact_len_exceeds(payload.get(), UNKNOWN_PAYLOAD_MAX_BYTES) {
                return Err(serde::de::Error::custom(
                    "unknown context payload exceeds size limit",
                ));
            }
            read(json, Record::Unknown)
        }
    }
}

/// A clipboard fragment's records: a record the contract does not accept is left out.
pub(crate) fn deserialize_context_records<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ComposerContextRecord>, D::Error> {
    deserialize_bounded_records(deserializer, |raw: Box<serde_json::value::RawValue>| {
        record_from_json(raw.get()).ok()
    })
}

fn deserialize_message_records<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ComposerContextRecord>, D::Error> {
    let values: Vec<serde_json::Value> = deserialize_bounded_records(deserializer, Some)?;
    let encoded = serde_json::to_string(&values).map_err(serde::de::Error::custom)?;
    if encoded.encode_utf16().count() > 16_000_000 {
        return Err(serde::de::Error::custom(
            "context records exceed the serialized size limit",
        ));
    }
    let records: Vec<ComposerContextRecord> = values
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect();
    let mut ids = std::collections::BTreeSet::new();
    if records
        .iter()
        .any(|record| !ids.insert(record.context_id()))
    {
        return Err(serde::de::Error::custom("duplicate context ids"));
    }
    Ok(records)
}

fn deserialize_unknown_payload<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<serde_json::Value, D::Error> {
    let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
    let encoded = serde_json::to_string(&value).map_err(serde::de::Error::custom)?;
    if encoded.encode_utf16().count() > 64_000 {
        return Err(serde::de::Error::custom(
            "unknown context payload exceeds size limit",
        ));
    }
    Ok(value)
}
