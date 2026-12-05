//! Thin bindings of the shared composer services.
use crate::{
    i18n::Text,
    screens::composer::{
        drafts::{ComposerDraftClient, ComposerDraftView},
        send::{FollowUpBehavior, PrimaryActionState},
    },
};
use futures::stream::LocalBoxStream;
use std::rc::Rc;
use std::{cell::RefCell, collections::BTreeMap};
use t3_client::{ClientError, composition::ClientRuntime, platform::Platform, types::ThreadKey};

use crate::runtime::tasks::watch;

pub fn citation_comments<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: &ThreadKey,
) -> t3_client::thread_views::composer::citation_comments::ComposerCitationCommentContext<P> {
    runtime.composer_citation_comments(key)
}

pub fn composer_voice<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
) -> t3_client::thread_views::composer::voice_service::ComposerVoiceSession {
    runtime.composer_voice()
}

pub fn chip_data(
    view: &t3_client::thread_views::composer::chips_service::ComposerChipsView,
) -> crate::screens::composer::chips::ChipData {
    crate::screens::composer::chips::ChipData {
        records: view.records.clone(),
        skills: view.skills.clone(),
        providers: view.providers.clone(),
        previews: view.previews.clone(),
        video_attachments: view.video_attachments.clone(),
        draft_attachments: view.draft_attachments.clone(),
        ..Default::default()
    }
}

type QuestionViews = BTreeMap<
    ThreadKey,
    (
        Rc<t3_client::thread_views::composer::questions_service::PendingUserInputView>,
        Rc<crate::screens::composer::questions::PendingUserInputView>,
    ),
>;
struct QuestionsBinding<P: Platform + Clone + 'static>(ClientRuntime<P>, RefCell<QuestionViews>);
pub fn pending_user_input<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
) -> Rc<dyn crate::screens::composer::questions::PendingUserInputClient> {
    Rc::new(QuestionsBinding(runtime.clone(), RefCell::default()))
}
pub fn composer_questions<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: ThreadKey,
) -> crate::screens::composer::questions::ComposerQuestions {
    use futures::StreamExt;
    let source = runtime.pending_user_input(&key);
    let mut changes = source.changes();
    let questions = crate::screens::composer::questions::ComposerQuestions::attach(
        pending_user_input(runtime),
        key,
    );
    let error = questions.error;
    watch(async move {
        while changes.next().await.is_some() {
            error.set(
                source
                    .view()
                    .and_then(|view| view.error.clone())
                    .map(crate::i18n::Text::content),
            );
        }
    });
    questions
}
impl<P: Platform + Clone + 'static> crate::screens::composer::questions::PendingUserInputClient
    for QuestionsBinding<P>
{
    fn changes(&self, key: &ThreadKey) -> LocalBoxStream<'static, ()> {
        self.0.pending_user_input(key).changes()
    }
    fn view(
        &self,
        key: &ThreadKey,
    ) -> Option<Rc<crate::screens::composer::questions::PendingUserInputView>> {
        self.0.pending_user_input(key).view().map(|view| {
            let mut cache = self.1.borrow_mut();
            if let Some((source, mapped)) = cache.get(key)
                && Rc::ptr_eq(source, &view)
            {
                return mapped.clone();
            }
            let mapped = Rc::new(question_view(&view));
            cache.insert(key.clone(), (view, mapped.clone()));
            mapped
        })
    }
    fn toggle_option(
        &self,
        key: &ThreadKey,
        request: &t3_contracts::base_schemas::RuntimeRequestId,
        question: &str,
        value: &str,
    ) -> Result<(), ClientError> {
        self.0
            .pending_user_input(key)
            .toggle_option(request, question, value)
    }
    fn advance(
        &self,
        key: &ThreadKey,
        request: &t3_contracts::base_schemas::RuntimeRequestId,
        question: &str,
    ) -> Result<(), ClientError> {
        self.0.pending_user_input(key).advance(request, question)
    }
    fn dismiss(
        &self,
        key: &ThreadKey,
        request: &t3_contracts::base_schemas::RuntimeRequestId,
    ) -> Result<(), ClientError> {
        self.0.pending_user_input(key).dismiss(request)
    }
}

/// The panel's `responseDisabled` is the web's `disabled || isResponding || !canRespond`
/// (ComposerPendingUserInputPanel.tsx); the client's `response_disabled` also closes while no
/// answer is chosen, which is the submit action's gate, not the options'.
pub fn question_view(
    view: &t3_client::thread_views::composer::questions_service::PendingUserInputView,
) -> crate::screens::composer::questions::PendingUserInputView {
    crate::screens::composer::questions::PendingUserInputView {
        request_id: view.request_id.clone(),
        questions: view.questions.clone(),
        question_index: view.question_index,
        selected_option_values: view.selected_option_values.clone(),
        using_custom_answer: view.using_custom_answer,
        disabled: view.disabled,
        // The client's `disabled` already includes a not-resumable request.
        response_disabled: view.disabled || view.is_responding,
        is_responding: view.is_responding,
        dismissible: view.dismissible,
        question_draft_key: view.question_draft_key.clone(),
        accepts_attachments: view.accepts_attachments,
    }
}

pub fn suggestion_request(
    request: &crate::screens::composer::suggestions::ComposerSuggestionRequest,
) -> t3_client::thread_views::composer::suggestions::SuggestionRequest {
    t3_client::thread_views::composer::suggestions::SuggestionRequest {
        trigger: request.trigger.clone(),
        generation: request.generation,
    }
}
pub fn suggestion_results(
    view: &t3_client::thread_views::composer::suggestions::SuggestionProjection,
) -> crate::screens::composer::suggestions::ComposerSuggestionResults {
    use crate::screens::composer::suggestions::{
        ComposerCommandItem, ComposerCommandItemKind, ComposerSuggestionRequest,
        ComposerSuggestionResults, SkillSourceKind,
    };
    use t3_client::thread_views::composer::suggestions::{SkillSource, SuggestionKind};
    ComposerSuggestionResults {
        request: ComposerSuggestionRequest {
            trigger: view.request.trigger.clone(),
            generation: view.request.generation,
        },
        items: view
            .items
            .iter()
            .map(|item| ComposerCommandItem {
                id: item.id.clone(),
                label: Text::content(item.label.clone()),
                description: Text::content(item.description.clone()),
                kind: match &item.kind {
                    SuggestionKind::Thread { .. } => ComposerCommandItemKind::Thread,
                    SuggestionKind::Path { directory } => ComposerCommandItemKind::Path {
                        directory: *directory,
                    },
                    SuggestionKind::Slash => ComposerCommandItemKind::SlashCommand,
                    SuggestionKind::ProviderSlash => ComposerCommandItemKind::ProviderSlashCommand,
                    SuggestionKind::Model {
                        driver,
                        provider_name,
                    } => ComposerCommandItemKind::Model {
                        driver: driver.clone(),
                        provider_name: provider_name.clone(),
                    },
                    SuggestionKind::Skill {
                        source,
                        display_name,
                    } => ComposerCommandItemKind::Skill {
                        source: match source {
                            SkillSource::App => SkillSourceKind::App,
                            SkillSource::Repo => SkillSourceKind::Repo,
                            SkillSource::Project => SkillSourceKind::Project,
                            SkillSource::Personal => SkillSourceKind::Personal,
                            SkillSource::System => SkillSourceKind::System,
                            SkillSource::Other => SkillSourceKind::Other,
                        },
                        display_name: display_name.clone(),
                    },
                },
            })
            .collect(),
        loading: view.loading,
        empty_state: Some(Text::client_key(view.empty_state.clone())),
    }
}

pub(super) struct StashBinding<P: Platform + Clone + 'static>(
    pub(super) t3_client::thread_views::composer::stash_service::PromptStashSession<P>,
);
pub fn prompt_stash<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    target: t3_client::thread_views::composer::target::ComposerTarget,
) -> Rc<dyn crate::screens::composer::stash::PromptStashClient> {
    Rc::new(StashBinding(runtime.prompt_stash(target)))
}
fn stash_error(error: ClientError) -> crate::screens::composer::stash::StashNotice {
    crate::screens::composer::stash::StashNotice {
        variant: crate::ui::toast::Variant::Error,
        title: Text::content(error.to_string()),
        description: None,
    }
}
fn stash_completion(
    result: Result<t3_client::thread_views::composer::stash_service::StashCompletion, ClientError>,
) -> crate::screens::composer::stash::StashResult {
    use t3_client::thread_views::composer::stash_service::StashMenu;
    result
        .map(|result| crate::screens::composer::stash::StashCompletion {
            notices: result
                .notices
                .into_iter()
                .map(|notice| crate::screens::composer::stash::StashNotice {
                    variant: if notice.warning {
                        crate::ui::toast::Variant::Warning
                    } else {
                        crate::ui::toast::Variant::Info
                    },
                    title: Text::client_key(notice.title),
                    description: notice.description.map(Text::content),
                })
                .collect(),
            menu: match result.menu {
                StashMenu::Keep => crate::screens::composer::stash::MenuRequest::Keep,
                StashMenu::Open => crate::screens::composer::stash::MenuRequest::Open,
                StashMenu::Close => crate::screens::composer::stash::MenuRequest::Close,
                StashMenu::Toggle => crate::screens::composer::stash::MenuRequest::Toggle,
            },
        })
        .map_err(stash_error)
}
fn stash_save_completion(
    result: Result<t3_client::thread_views::composer::stash_service::StashCompletion, ClientError>,
) -> crate::screens::composer::stash::StashResult {
    use crate::screens::composer::stash::{MenuRequest, StashCompletion, StashNotice};
    use crate::ui::toast::Variant;
    use t3_client::platform::PlatformError;

    match result {
        Err(ClientError::Cancelled) => Ok(StashCompletion {
            notices: vec![StashNotice {
                variant: Variant::Info,
                title: "Could not stash this prompt".into(),
                description: Some("The composer or stash changed while the prompt was being saved. Stash again.".into()),
            }],
            menu: MenuRequest::Keep,
        }),
        Err(ClientError::Platform(PlatformError::Storage(_))) => Err(StashNotice {
            variant: Variant::Error,
            title: "Could not stash this prompt".into(),
            description: Some(
                "Browser storage rejected the write, so the composer was left as-is. Free up site data and try again.".into(),
            ),
        }),
        rejection @ Err(ClientError::Rejected { .. }) => stash_completion(rejection),
        Err(_) => Err(StashNotice {
            variant: Variant::Error,
            title: "Could not stash this prompt".into(),
            description: None,
        }),
        Ok(result) => stash_completion(Ok(result)),
    }
}
impl<P: Platform + Clone + 'static> crate::screens::composer::stash::PromptStashClient
    for StashBinding<P>
{
    fn snapshot(&self) -> crate::screens::composer::stash::StashSnapshot {
        let view = self.0.snapshot();
        crate::screens::composer::stash::StashSnapshot {
            entries: view
                .entries
                .into_iter()
                .map(crate::runtime::Shared)
                .collect(),
            can_stash: view.can_stash,
            question_pending: view.question_pending,
            stash_revision: view.stash_revision,
            can_restore: view.can_restore,
            can_delete: view.can_delete,
        }
    }
    fn changes(&self) -> LocalBoxStream<'static, ()> {
        self.0.changes()
    }
    fn stash_current(
        &self,
    ) -> futures::future::LocalBoxFuture<'static, crate::screens::composer::stash::StashResult>
    {
        use futures::FutureExt;
        self.0
            .stash_current()
            .map(stash_save_completion)
            .boxed_local()
    }
    fn restore(
        &self,
        id: String,
    ) -> Result<
        futures::future::LocalBoxFuture<'static, crate::screens::composer::stash::StashResult>,
        crate::screens::composer::stash::StashNotice,
    > {
        use futures::FutureExt;
        match self.0.restore(id) {
            Ok(restore) => Ok(restore.map(stash_completion).boxed_local()),
            Err(ClientError::Cancelled) => {
                Ok(futures::future::ready(stash_completion(Ok(Default::default()))).boxed_local())
            }
            Err(error) => Err(stash_error(error)),
        }
    }
    fn delete(
        &self,
        id: String,
    ) -> futures::future::LocalBoxFuture<'static, crate::screens::composer::stash::StashResult>
    {
        use futures::FutureExt;
        self.0.delete(id).map(stash_completion).boxed_local()
    }
}

type BannerViews = Vec<(
    Rc<t3_client::thread_views::composer::banners::ComposerNotice>,
    Rc<crate::screens::composer::banners::ComposerBannerStackItem>,
)>;
pub struct ComposerBannerBinding {
    invoke: Rc<dyn Fn(String, String)>,
    views: RefCell<BannerViews>,
}
impl ComposerBannerBinding {
    pub fn new(invoke: Rc<dyn Fn(String, String)>) -> Self {
        Self {
            invoke,
            views: RefCell::default(),
        }
    }
    pub fn snapshot(
        &self,
        notices: &[Rc<t3_client::thread_views::composer::banners::ComposerNotice>],
    ) -> Vec<Rc<crate::screens::composer::banners::ComposerBannerStackItem>> {
        let mut views = self.views.borrow_mut();
        let mapped = notices
            .iter()
            .map(|notice| {
                let title = crate::i18n::tr(
                    notice.title_template,
                    &notice
                        .title_arguments
                        .iter()
                        .map(|(key, value)| (key.as_str(), crate::i18n::Value::from(value.clone())))
                        .collect::<Vec<_>>(),
                );
                let rendered = views
                    .iter()
                    .find(|(source, rendered)| {
                        Rc::ptr_eq(source, notice)
                            && rendered.title.text.resolve().to_string() == title
                    })
                    .map(|(_, rendered)| rendered.clone())
                    .unwrap_or_else(|| {
                        composer_banner_items(std::slice::from_ref(notice), self.invoke.clone())
                            .remove(0)
                    });
                (notice.clone(), rendered)
            })
            .collect::<Vec<_>>();
        let result = mapped
            .iter()
            .map(|(_, rendered)| rendered.clone())
            .collect();
        *views = mapped;
        result
    }
}
pub fn composer_banner_items(
    notices: &[Rc<t3_client::thread_views::composer::banners::ComposerNotice>],
    invoke: Rc<dyn Fn(String, String)>,
) -> Vec<Rc<crate::screens::composer::banners::ComposerBannerStackItem>> {
    use crate::i18n::Text;
    use crate::screens::composer::banners::{ComposerBannerGroup, ComposerBannerStackItem};
    use crate::ui::{
        alert::composer_banner::Variant,
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
    };
    use nsh_core::prelude::*;
    use t3_client::thread_views::composer::banners::{BannerGroup, BannerVariant};
    notices
        .iter()
        .map(|notice| {
            let actions = notice.actions.clone();
            let id = notice.id.clone();
            let invoke = invoke.clone();
            let dismiss_invoke = invoke.clone();
            let dismiss_id = id.clone();
            Rc::new(ComposerBannerStackItem {
                id: notice.id.clone(),
                variant: match notice.variant {
                    BannerVariant::Default => Variant::Default,
                    BannerVariant::Info => Variant::Info,
                    BannerVariant::Success => Variant::Success,
                    BannerVariant::Warning => Variant::Warning,
                    BannerVariant::Error => Variant::Error,
                },
                group: match notice.group {
                    BannerGroup::Environment => ComposerBannerGroup::Environment,
                    BannerGroup::Attention => ComposerBannerGroup::Attention,
                },
                icon: match notice.icon {
                    t3_client::thread_views::composer::banners::BannerIcon::Disconnected => {
                        Icon::WifiOff
                    }
                    t3_client::thread_views::composer::banners::BannerIcon::UpdateRunning => {
                        Icon::Download
                    }
                    t3_client::thread_views::composer::banners::BannerIcon::UpdateFailed => {
                        Icon::CircleAlert
                    }
                    t3_client::thread_views::composer::banners::BannerIcon::Feedback => {
                        Icon::MessageSquare
                    }
                },
                custom_icon: None,
                title: Text::content(crate::i18n::tr(
                    notice.title_template,
                    &notice
                        .title_arguments
                        .iter()
                        .map(|(key, value)| (key.as_str(), crate::i18n::Value::from(value.clone())))
                        .collect::<Vec<_>>(),
                ))
                .into(),
                description: notice
                    .description
                    .clone()
                    .map(|text| {
                        if notice.description_is_key {
                            Text::client_key(text)
                        } else {
                            Text::content(text)
                        }
                    })
                    .map(Into::into),
                children: None,
                actions: Some(Rc::new(move || {
                    let mut row = view().flex_row();
                    for action in &actions {
                        let id = id.clone();
                        let action_id = action.id.clone();
                        let invoke = invoke.clone();
                        row = row.child(button(
                            ButtonContent::Label(
                                Text::client_key(action.label.clone()).resolve().to_string(),
                            ),
                            ButtonVariant::Ghost,
                            ButtonSize::Xs,
                            || false,
                            move || invoke(id.clone(), action_id.clone()),
                        ));
                    }
                    row.into_element()
                })),
                dismiss_label: notice.dismiss_label.clone().map(Text::client_key),
                on_dismiss: notice.dismiss_label.as_ref().map(|_| {
                    Rc::new(move || dismiss_invoke(dismiss_id.clone(), "dismiss".into()))
                        as Rc<dyn Fn()>
                }),
            })
        })
        .collect()
}

type DraftViews = BTreeMap<
    ThreadKey,
    (
        Rc<t3_client::thread_views::composer::draft_service::ComposerDraftView>,
        Rc<ComposerDraftView>,
    ),
>;

pub fn composer_attachments<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    target: &t3_client::thread_views::composer::target::ComposerTarget,
) -> Result<t3_client::thread_views::composer::attachment_intake::AttachmentSession, ClientError> {
    runtime.composer_attachments(target)
}
struct DraftBinding<P: Platform + 'static>(
    Rc<t3_client::thread_views::composer::draft_service::ComposerDraftService<P>>,
    RefCell<DraftViews>,
);

pub fn composer_drafts<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
) -> Rc<dyn ComposerDraftClient> {
    Rc::new(DraftBinding(runtime.composer_drafts(), RefCell::default()))
}

impl<P: Platform + 'static> ComposerDraftClient for DraftBinding<P> {
    fn changes(&self, _: &ThreadKey) -> LocalBoxStream<'static, ()> {
        self.0.changes()
    }
    fn view(&self, key: &ThreadKey) -> Rc<ComposerDraftView> {
        let view = self.0.view(key);
        if let Some((_, mapped)) = self
            .1
            .borrow()
            .get(key)
            .filter(|(prior, _)| Rc::ptr_eq(prior, &view))
        {
            return mapped.clone();
        }
        let mapped = Rc::new(ComposerDraftView {
            draft_key: view.draft_key.clone(),
            revision: view.revision,
            prompt: view.prompt.clone(),
            cursor: view.cursor,
            loaded: view.loaded,
            writable: view.writable,
            error: view.error.as_ref().map(|e| Text::content(e.to_string())),
        });
        self.1
            .borrow_mut()
            .insert(key.clone(), (view, mapped.clone()));
        mapped
    }
    fn set_prompt(
        &self,
        key: &ThreadKey,
        prompt: String,
        cursor: usize,
    ) -> Result<(), ClientError> {
        self.0.set_prompt(key, prompt, cursor)
    }
    fn import_pasted_context(
        &self,
        key: &ThreadKey,
        text: &str,
        html: &str,
    ) -> Result<String, ClientError> {
        self.0.import_pasted_context(key, text, html)
    }
}

pub fn primary_action_state(
    state: &t3_client::thread_views::composer::actions::PrimaryActionState,
) -> PrimaryActionState {
    PrimaryActionState {
        pending_action: state.pending_action.as_ref().map(|view| {
            crate::screens::composer::send::PendingActionState {
                question_index: view.question_index,
                is_last_question: view.is_last_question,
                can_advance: view.can_advance,
                is_responding: view.is_responding,
                is_complete: view.is_complete,
            }
        }),
        can_operate_thread: state.can_operate_thread,
        is_running: state.is_running,
        can_interrupt: state.can_interrupt,
        run_id: state.run_id.clone(),
        follow_up_behavior: state.follow_up_behavior.map(|value| match value {
            t3_client::thread_views::composer::actions::FollowUpBehavior::Queue => {
                FollowUpBehavior::Queue
            }
            t3_client::thread_views::composer::actions::FollowUpBehavior::Steer => {
                FollowUpBehavior::Steer
            }
        }),
        can_steer: state.can_steer,
        is_send_busy: state.is_send_busy,
        send_disabled_reason: state.send_disabled_reason.clone().map(Text::client_key),
        is_environment_unavailable: state.is_environment_unavailable,
        is_preparing_worktree: state.is_preparing_worktree,
        has_sendable_content: state.has_sendable_content,
        can_resume: state.can_resume,
        ..Default::default()
    }
}

pub fn model_picker_data(
    view: &t3_client::thread_views::composer::model_service::ComposerModelsView,
) -> Rc<crate::screens::composer::model_picker::PickerData> {
    use crate::screens::composer::model_picker::{ModelKey, PickerData, PickerProvider};
    Rc::new(PickerData {
        providers: view
            .providers
            .iter()
            .map(|provider| PickerProvider {
                snapshot: provider.snapshot.clone(),
                display_name: provider.display_name.clone(),
                enabled: provider.enabled,
                available: provider.available,
                ready: provider.ready,
                continuation_group: provider.continuation_group.clone(),
                accent_color: provider.accent.clone(),
                acp_agent_id: provider.acp_agent.clone(),
                acp_icon_url: provider.acp_icon.clone(),
                options: provider.options.clone(),
            })
            .collect(),
        selection: ModelKey::from(&view.selection),
        selected_models: None,
        favorites: view
            .favorites
            .iter()
            .map(|favorite| ModelKey {
                instance_id: favorite.provider.clone(),
                model: favorite.model.0.clone(),
            })
            .collect(),
        locked_provider: view.locked_provider.clone(),
        locked_continuation_group: view.locked_continuation_group.clone(),
        disabled_models: view
            .disabled_models
            .iter()
            .map(|((instance, model), reason)| {
                (
                    ModelKey {
                        instance_id: instance.clone(),
                        model: model.clone(),
                    },
                    reason.clone(),
                )
            })
            .collect(),
    })
}

pub fn model_catalog_state(
    state: &t3_client::thread_views::composer::model_service::ModelCatalogState,
) -> crate::screens::composer::model_picker::CatalogState {
    use crate::screens::composer::model_picker::CatalogState;
    use t3_client::thread_views::composer::model_service::ModelCatalogState as Client;
    match state {
        Client::Ready => CatalogState::Ready,
        Client::Loading => CatalogState::Loading,
        Client::Offline => CatalogState::Offline,
        Client::Denied(reason) => CatalogState::Denied(reason.clone()),
        Client::Unsupported(reason) => CatalogState::Unsupported(reason.clone()),
        Client::Error(reason) => CatalogState::Error(reason.clone()),
    }
}

pub fn model_traits(
    view: &t3_client::thread_views::composer::model_service::ComposerModelsView,
) -> crate::screens::composer::model_picker::TraitsView {
    use crate::screens::composer::model_picker::{ModelKey, TraitsView};
    TraitsView {
        model: Some(ModelKey::from(&view.selection)),
        reasoning: view.traits.reasoning.clone(),
        others: view.traits.others.clone(),
        speed: view.traits.speed.clone(),
        ultracode: view.traits.ultracode.clone(),
        summary: Some(view.traits.summary.clone()),
        disabled_reason: None,
        unavailable: view.traits.unavailable,
    }
}

pub fn ranked_model_search() -> crate::screens::composer::model_picker::Search {
    use crate::screens::composer::model_picker::ModelKey;
    use t3_client::thread_views::composer::model_search::{
        PickerSearchItem, rank_model_picker_search,
    };
    Rc::new(|data, query| {
        let entries = data
            .providers
            .iter()
            .flat_map(|provider| {
                provider.options.iter().map(move |option| {
                    let key = ModelKey {
                        instance_id: provider.snapshot.instance_id.clone(),
                        model: option.slug.clone(),
                    };
                    let item = PickerSearchItem {
                        driver_kind: provider.snapshot.driver.0.clone(),
                        provider_display_name: provider.display_name.clone(),
                        name: option.name.clone(),
                        short_name: option.short_name.clone(),
                        sub_provider: option.sub_provider.clone(),
                        is_favorite: data.favorites.contains(&key),
                    };
                    (key, item)
                })
            })
            .collect::<Vec<_>>();
        let items = entries
            .iter()
            .map(|(_, item)| item.clone())
            .collect::<Vec<_>>();
        rank_model_picker_search(&items, query)
            .into_iter()
            .map(|index| entries[index].0.clone())
            .collect()
    })
}

/// CMP-MODEL for a thread composer: the controlled picker over the thread's client model session.
/// `failure` receives operation errors for the composer's error line (server detail is content).
pub fn thread_model_picker<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    key: &ThreadKey,
    handle: crate::screens::composer::model_picker::PickerHandle,
) -> crate::screens::composer::model_picker::PickerProps {
    model_picker_for_session(runtime.composer_models(key), handle, false)
}

pub(crate) fn model_picker_for_session<P: Platform + Clone + 'static>(
    session: t3_client::thread_views::composer::model_service::ComposerModelsSession<P>,
    handle: crate::screens::composer::model_picker::PickerHandle,
    report_interruption: bool,
) -> crate::screens::composer::model_picker::PickerProps {
    use crate::screens::composer::model_picker::{CatalogState, PickerProps};
    use futures::StreamExt;
    use nsh_core::prelude::*;
    let mut changes = session.changes();
    let current = signal(session.snapshot());
    let failure = signal(None::<String>);
    let watching = session.clone();
    watch(async move {
        while changes.next().await.is_some() {
            current.set(watching.snapshot());
        }
    });
    // Picks come from rows the popover rebuilds; their tasks run under the picker's owner.
    let tasks = crate::runtime::tasks::TaskOwner::here();
    let report =
        move |operation: futures::future::LocalBoxFuture<'static, Result<(), ClientError>>| {
            failure.set(None);
            tasks.spawn(async move {
                if let Err(error) = operation.await
                    && (!report_interruption || !crate::ui::toast::report_interrupted_write(&error))
                {
                    failure.set(Some(error.to_string()));
                }
            });
        };
    let picking = session.clone();
    let mut props = PickerProps::new(
        computed(move || model_picker_data(&current.get())).into(),
        move |model| {
            report(
                picking.set_model_selection(t3_contracts::model_selection::ModelSelection {
                    instance_id: model.instance_id,
                    model: model.model,
                    options: None,
                }),
            );
        },
    );
    props.catalog = computed(move || {
        failure.get().map_or_else(
            || model_catalog_state(&current.get().state),
            CatalogState::Error,
        )
    })
    .into();
    props.traits = computed(move || model_traits(&current.get())).into();
    props.search = Some(ranked_model_search());
    let favorites = session.clone();
    props.on_toggle_favorite = Some(Rc::new(move |model| {
        report(favorites.toggle_model_favorite(model.instance_id, model.model))
    }));
    let options = session.clone();
    props.on_option_pick = Some(Rc::new(move |model, selection| {
        report(options.change_model_trait(model.instance_id, model.model, selection))
    }));
    props.on_refresh = Some(Rc::new(move || {
        if current.get_untracked().can_refresh {
            let refresh = session.refresh_model_catalog();
            if report_interruption {
                report(refresh);
            } else {
                tasks.spawn(async move {
                    let _ = refresh.await;
                });
            }
        }
    }));
    props.handle = Some(handle);
    props
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupted_stash_save_leaves_the_drawer_and_shows_an_info_toast() {
        use crate::screens::composer::stash::MenuRequest;

        let Ok(completion) = stash_save_completion(Err(ClientError::Cancelled)) else {
            panic!("a cancelled save should not show an error toast");
        };
        assert!(matches!(completion.menu, MenuRequest::Keep));
        assert_eq!(completion.notices.len(), 1);
        assert_eq!(
            completion.notices[0].variant,
            crate::ui::toast::Variant::Info
        );
    }

    #[test]
    fn a_stash_storage_error_still_shows_an_error_toast() {
        let failure = t3_client::platform::PlatformError::Storage("disk full".into());
        let Err(notice) = stash_save_completion(Err(failure.into())) else {
            panic!("a storage error should still produce a notice");
        };
        assert_eq!(notice.variant, crate::ui::toast::Variant::Error);
        assert_eq!(
            notice.title.resolve().to_string(),
            "Could not stash this prompt"
        );
        assert_eq!(
            notice
                .description
                .expect("storage recovery instructions")
                .resolve()
                .to_string(),
            "Browser storage rejected the write, so the composer was left as-is. Free up site data and try again."
        );
    }

    #[test]
    fn an_entry_restored_in_another_window_is_quiet_from_the_drawer_and_shortcut() {
        use crate::screens::composer::stash::MenuRequest;
        use futures::{executor::LocalPool, task::LocalSpawnExt};
        use t3_client::{
            ClientStore,
            testing::FakePlatform,
            thread_views::composer::target::ComposerTarget,
            types::{EnvironmentId, ThreadId},
        };
        use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

        for shortcut in [false, true] {
            let mut pool = LocalPool::new();
            let platform = FakePlatform::default();
            let spawner = pool.spawner();
            let make_window = |name: &str| {
                let spawner = spawner.clone();
                let runtime = ClientRuntime::new(
                    platform.clone(),
                    ClientStore::default(),
                    OrchestrationV2CreationSource::Web,
                    Rc::new(move |future| spawner.spawn_local(future).expect("spawn client task")),
                );
                let key = ThreadKey {
                    environment: EnvironmentId("env".into()),
                    thread: ThreadId(name.into()),
                };
                let binding = prompt_stash(&runtime, ComposerTarget::Thread(key.clone()));
                (runtime, key, binding)
            };
            let (first, first_key, first_stash) = make_window("first");
            pool.run_until_stalled();

            first
                .composer_drafts()
                .set_prompt(&first_key, "Parked".into(), 6)
                .expect("seed the first editor");
            assert!(pool.run_until(first_stash.stash_current()).is_ok());
            let (second, second_key, second_stash) = make_window("second");
            pool.run_until_stalled();
            let id = first_stash.snapshot().entries[0].id.clone();
            let stale_restore = if shortcut {
                first_stash.stash_current()
            } else {
                first_stash
                    .restore(id.clone())
                    .unwrap_or_else(|_| panic!("first drawer should have captured the entry"))
            };
            let Ok(restore) = second_stash.restore(id.clone()) else {
                panic!("second drawer should have captured the entry");
            };
            assert!(pool.run_until(restore).is_ok());
            let Ok(completion) = pool.run_until(stale_restore) else {
                panic!("a stale restore should finish without an error toast");
            };
            assert!(completion.notices.is_empty());
            assert_eq!(completion.menu, MenuRequest::Keep);
            assert!(first.composer_drafts().view(&first_key).prompt.is_empty());
            assert_eq!(
                &*second.composer_drafts().view(&second_key).prompt,
                "Parked"
            );
            assert!(first_stash.snapshot().entries.is_empty());
            let Ok(restore) = first_stash.restore(id) else {
                panic!("a row click queued before the drawer refreshed should stay quiet");
            };
            assert!(pool.run_until(restore).is_ok());
        }
    }

    #[test]
    fn stash_storage_errors_distinguish_refusal_from_a_committed_stash_after_reload() {
        use futures::{executor::LocalPool, task::LocalSpawnExt};
        use t3_client::{
            ClientStore,
            testing::FakePlatform,
            thread_views::composer::{stash_service, target::ComposerTarget},
            types::{EnvironmentId, ThreadId},
        };
        use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

        for after_commit in [false, true] {
            let mut pool = LocalPool::new();
            let platform = FakePlatform::default();
            let spawner = pool.spawner();
            let new_window = || {
                let spawner = spawner.clone();
                ClientRuntime::new(
                    platform.clone(),
                    ClientStore::default(),
                    OrchestrationV2CreationSource::Web,
                    Rc::new(move |future| spawner.spawn_local(future).expect("spawn client task")),
                )
            };
            let runtime = new_window();
            let key = ThreadKey {
                environment: EnvironmentId("env".into()),
                thread: ThreadId("first".into()),
            };
            let target = ComposerTarget::Thread(key.clone());
            let binding = prompt_stash(&runtime, target.clone());
            pool.run_until_stalled();
            let drafts = runtime.composer_drafts();
            let saved_prompt = if after_commit { "Earlier" } else { "Parked" };
            drafts
                .set_prompt(&key, saved_prompt.into(), saved_prompt.len())
                .expect("type prompt");
            pool.run_until(drafts.flush())
                .expect("persist the existing draft");
            drafts
                .set_prompt(&key, "Parked".into(), 6)
                .expect("edit prompt before stashing");
            if !after_commit {
                platform.fail_next_transaction_in(&stash_service::storage_key().namespace);
            }
            let result = if after_commit {
                let release = platform.defer_transaction();
                let operation = binding.stash_current();
                let (finish, mut done) = futures::channel::oneshot::channel();
                spawner
                    .spawn_local(async move {
                        let _ = finish.send(operation.await);
                    })
                    .expect("start stash");
                pool.run_until_stalled();
                assert!(done.try_recv().expect("stash still running").is_none());
                platform.fail_next_read("current");
                release.send(()).expect("release held stash transaction");
                pool.run_until(done).expect("stash completed")
            } else {
                pool.run_until(binding.stash_current())
            };
            let expected = if after_commit {
                let Ok(completion) = result else {
                    panic!("a committed stash should succeed with a draft warning");
                };
                let [notice] = completion.notices.as_slice() else {
                    panic!("expected one draft warning");
                };
                assert_eq!(notice.variant, crate::ui::toast::Variant::Warning);
                assert_eq!(
                    notice.title.resolve().to_string(),
                    "Prompt stashed, but the composer draft could not be saved"
                );
                ""
            } else {
                let Err(notice) = result else {
                    panic!("an unsuccessful stash should show an error");
                };
                assert_eq!(notice.variant, crate::ui::toast::Variant::Error);
                assert_eq!(
                    notice.title.resolve().to_string(),
                    "Could not stash this prompt"
                );
                assert_eq!(
                    notice
                        .description
                        .expect("storage recovery instructions")
                        .resolve()
                        .to_string(),
                    "Browser storage rejected the write, so the composer was left as-is. Free up site data and try again."
                );
                "Parked"
            };
            assert_eq!(&*drafts.view(&key).prompt, expected);
            assert_eq!(binding.snapshot().entries.len(), usize::from(after_commit));
            let reloaded = new_window();
            let reloaded_stash = prompt_stash(&reloaded, target);
            pool.run_until_stalled();
            assert_eq!(&*reloaded.composer_drafts().view(&key).prompt, expected);
            assert_eq!(
                reloaded_stash.snapshot().entries.len(),
                usize::from(after_commit)
            );
            if after_commit {
                assert_eq!(reloaded_stash.snapshot().entries[0].prompt, "Parked");
            }
        }
    }

    #[test]
    fn stashing_reports_that_file_uploads_need_to_finish() {
        let Err(notice) = stash_save_completion(Err(ClientError::Rejected {
            message: "Wait for file uploads before stashing this prompt".into(),
            detail: None,
        })) else {
            panic!("an unfinished upload should prevent stashing");
        };
        assert_eq!(notice.variant, crate::ui::toast::Variant::Error);
        assert_eq!(
            notice.title.resolve().to_string(),
            "Wait for file uploads before stashing this prompt"
        );
    }

    #[test]
    fn an_unanswered_question_still_takes_options_and_digits() {
        let client = t3_client::thread_views::composer::questions_service::PendingUserInputView {
            request_id: t3_contracts::base_schemas::RuntimeRequestId("request".into()),
            questions: Rc::new(Vec::new()),
            question_index: 0,
            selected_option_values: Vec::new(),
            using_custom_answer: false,
            disabled: false,
            response_disabled: true,
            is_responding: false,
            dismissible: true,
            question_draft_key: String::new(),
            accepts_attachments: false,
            can_previous: false,
            is_last_question: true,
            is_complete: false,
            error: None,
        };
        assert!(!question_view(&client).response_disabled);
        let responding =
            t3_client::thread_views::composer::questions_service::PendingUserInputView {
                is_responding: true,
                ..client.clone()
            };
        assert!(question_view(&responding).response_disabled);
        let disabled = t3_client::thread_views::composer::questions_service::PendingUserInputView {
            disabled: true,
            ..client
        };
        assert!(question_view(&disabled).response_disabled);
    }
}
