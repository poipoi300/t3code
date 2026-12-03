//! The managed ChatGPT handoff and account picker as Providers settings and onboarding show them
//! (`CodexSetupSection.tsx`, `ChatGptAccountPicker.tsx`). A screen owns one [`SignIn`], so a
//! sign-in outlives the rows that redraw around it. It belongs to the (machine, provider) view
//! that started it ([`SignIn::hold`]) and ends when that view goes, as unmounting the keyed
//! `ManagedCodexSetup` does in TypeScript.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use futures::{
    FutureExt,
    future::{AbortHandle, Abortable, LocalBoxFuture},
};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    platform::Platform,
    services::providers::chatgpt::{
        ChatGptHandoff, ChatGptHandoffStep, ChatGptTransfer, chatgpt_account_email,
    },
    types::EnvironmentId,
};
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString,
    provider_instance::ProviderInstanceId,
    provider_setup::{
        ProviderAuthInteraction, ProviderAuthPhase, ProviderAuthState, ProviderInstallPhase,
        ProviderInstallState,
    },
};

use crate::{
    i18n::{Text, Value, t, tr},
    runtime::{
        services::links::{LinkOpener, link_opener_here},
        tasks::TaskOwner,
    },
    screens::settings::shell::region,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        switch::{ControlState, radio, radio_group},
        toast::{ToastOptions, Variant, toast_manager},
    },
};

type Outcome<T = ()> = LocalBoxFuture<'static, Result<T, ClientError>>;

/// [`ChatGptHandoff`] without its platform type.
pub(crate) trait Handoff {
    fn authorize(
        self: Rc<Self>,
        method: String,
        enable: bool,
        progress: Box<dyn FnMut(ChatGptHandoffStep)>,
    ) -> Outcome<ChatGptTransfer>;
    fn link(self: Rc<Self>, transfer: Rc<ChatGptTransfer>) -> Outcome;
    fn cancel_install(self: Rc<Self>, operation: TrimmedNonEmptyString) -> Outcome;
    /// Fails once a computer's session is no longer the one the sign-in started on.
    fn check(&self) -> Result<(), ClientError>;
    /// Fails once the target's is not: all that a finished sign-in still needs.
    fn check_target(&self) -> Result<(), ClientError>;
}

impl<P: Platform + Clone + 'static> Handoff for ChatGptHandoff<P> {
    fn authorize(
        self: Rc<Self>,
        method: String,
        enable: bool,
        progress: Box<dyn FnMut(ChatGptHandoffStep)>,
    ) -> Outcome<ChatGptTransfer> {
        async move { ChatGptHandoff::authorize(&self, &method, enable, progress).await }
            .boxed_local()
    }
    fn link(self: Rc<Self>, transfer: Rc<ChatGptTransfer>) -> Outcome {
        async move { ChatGptHandoff::link(&self, &transfer).await }.boxed_local()
    }
    fn cancel_install(self: Rc<Self>, operation: TrimmedNonEmptyString) -> Outcome {
        async move { ChatGptHandoff::cancel_install(&self, operation).await }.boxed_local()
    }
    fn check(&self) -> Result<(), ClientError> {
        ChatGptHandoff::check(self)
    }
    fn check_target(&self) -> Result<(), ClientError> {
        ChatGptHandoff::check_target(self)
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) enum Stage {
    #[default]
    Idle,
    Starting,
    Installing(Rc<ProviderInstallState>),
    Authorizing(Rc<ProviderAuthState>),
    Linking,
    /// Imported; the provider has yet to report the account.
    Linked,
    /// The import failed and can be retried.
    NotLinked,
}

type Key = (EnvironmentId, ProviderInstanceId);

#[derive(Clone)]
struct Attempt {
    handoff: Rc<dyn Handoff>,
    abort: AbortHandle,
    transfer: Option<Rc<ChatGptTransfer>>,
    /// The import's reply was lost, which has been said.
    lost: bool,
}

#[derive(Clone)]
struct Picker {
    key: Key,
    accounts: Vec<(String, String)>,
    select: Rc<dyn Fn(String)>,
    removal: Option<AccountRemoval>,
}

/// `ChatGptAccountPicker`'s "Remove connection": the saved accounts as the live sign-in state
/// lists them, and how to remove one.
#[derive(Clone)]
pub(crate) struct AccountRemoval {
    /// The saved accounts, tracked: `(auth method, name, removable)`.
    pub(crate) accounts: Rc<dyn Fn() -> Vec<(String, String, bool)>>,
    /// The session may remove saved sign-ins (`providers:manage`).
    pub(crate) allowed: bool,
    pub(crate) busy: Signal<bool>,
    pub(crate) error: Signal<Option<String>>,
    pub(crate) remove: Rc<dyn Fn(String)>,
}

pub(crate) struct SignIn {
    tasks: TaskOwner,
    opener: LinkOpener,
    key: Signal<Option<Key>>,
    stage: Signal<Stage>,
    error: Signal<Option<String>>,
    attempt: RefCell<Option<Attempt>>,
    /// Counts ends. A task still running after one writes nothing here.
    serial: Cell<u64>,
    /// The key of every mounted view of a sign-in.
    views: RefCell<Vec<Key>>,
    /// The auth method this attempt asked for, naming the account to continue with.
    method: RefCell<String>,
    opened: Cell<bool>,
    picker: Signal<Option<Shared>>,
    picker_open: Signal<bool>,
}

/// Signal values must compare; two pickers are the same only if they are one opening.
#[derive(Clone)]
struct Shared(Rc<Picker>);
impl PartialEq for Shared {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl SignIn {
    /// Call in a screen's component body.
    pub(crate) fn here() -> Rc<Self> {
        Rc::new(Self {
            tasks: TaskOwner::here(),
            opener: link_opener_here(),
            key: signal(None),
            stage: signal(Stage::Idle),
            error: signal(None),
            attempt: RefCell::new(None),
            serial: Cell::new(0),
            views: RefCell::default(),
            method: RefCell::default(),
            opened: Cell::new(false),
            picker: signal(None),
            picker_open: signal(false),
        })
    }

    /// The stage and failure of the sign-in of this instance, tracked.
    pub(crate) fn status(&self, key: &Key) -> (Stage, Option<String>) {
        if self.key.with(|current| current.as_ref() == Some(key)) {
            (self.stage.get(), self.error.get())
        } else {
            (Stage::Idle, None)
        }
    }

    /// Call where a view of `key`'s sign-in is built: a provider's managed account row, an
    /// open welcome card. The sign-in and account picker of `key` end when its last view goes,
    /// whatever took it: another machine, provider or setup mode, a closed card, a dropped
    /// connection.
    pub(crate) fn hold(self: &Rc<Self>, key: Key) {
        self.views.borrow_mut().push(key.clone());
        let this = self.clone();
        cleanup(move || {
            {
                let mut views = this.views.borrow_mut();
                if let Some(index) = views.iter().position(|view| *view == key) {
                    views.swap_remove(index);
                }
            }
            // A redraw disposes the old view before it builds the next, so look after both.
            let after = this.clone();
            this.tasks.spawn(async move { after.leave(&key) });
        });
    }

    /// Ends what belongs to `key` if no view shows it any more.
    fn leave(&self, key: &Key) {
        if !self.views.borrow().contains(key) {
            self.end(key);
        }
    }

    /// Ends what belongs to `key` although its view stays. Safe to call while building it.
    pub(crate) fn withdraw(self: &Rc<Self>, key: Key) {
        let this = self.clone();
        self.tasks.spawn(async move { this.end(&key) });
    }

    fn end(&self, key: &Key) {
        let signing = self.key.get_untracked().as_ref() == Some(key);
        let picking = self.picker_open.get_untracked()
            && self
                .picker
                .get_untracked()
                .is_some_and(|picker| picker.0.key == *key);
        if !signing && !picking {
            return;
        }
        if signing {
            let attempt = self.attempt.borrow().clone();
            if self.stage.get_untracked() == Stage::Linking {
                // The import is on its way: it runs on, to report how it went.
                self.attempt.take();
            } else if let Some(attempt) = attempt
                && !attempt.lost
            {
                let pending = match attempt.transfer {
                    Some(_) => attempt.handoff.check_target(),
                    None => attempt.handoff.check(),
                };
                // A machine that drops takes its view along: say why the sign-in ended.
                if let Err(error) = pending {
                    notify(&error);
                }
            }
        }
        self.reset();
    }

    fn reset(&self) {
        self.serial.set(self.serial.get() + 1);
        if let Some(attempt) = self.attempt.take() {
            attempt.abort.abort();
        }
        self.picker_open.set(false);
        self.key.set(None);
        self.stage.set(Stage::Idle);
        self.error.set(None);
    }

    /// The provider reports the linked account, so nothing is left to finish.
    pub(crate) fn settled(&self, key: &Key) {
        if self.key.get_untracked().as_ref() == Some(key)
            && self.stage.get_untracked() == Stage::Linked
        {
            self.reset();
        }
    }

    pub(crate) fn start(
        self: &Rc<Self>,
        key: Key,
        handoff: Result<Rc<dyn Handoff>, ClientError>,
        method: String,
        enable: bool,
    ) {
        self.reset();
        self.key.set(Some(key));
        let handoff = match handoff {
            Ok(handoff) => handoff,
            Err(error) => return self.fail(error),
        };
        self.stage.set(Stage::Starting);
        self.method.replace(method.clone());
        self.opened.set(false);
        let (abort, registration) = AbortHandle::new_pair();
        self.attempt.replace(Some(Attempt {
            handoff: handoff.clone(),
            abort,
            transfer: None,
            lost: false,
        }));
        let this = self.clone();
        let progress = this.clone();
        self.tasks.spawn(async move {
            let flow = async move {
                let progress = Box::new(move |step| progress.advance(step));
                match handoff.authorize(method, enable, progress).await {
                    Ok(transfer) => {
                        if let Some(attempt) = this.attempt.borrow_mut().as_mut() {
                            attempt.transfer = Some(Rc::new(transfer));
                        }
                        this.link().await;
                    }
                    Err(error) => this.fail(error),
                }
            };
            let _ = Abortable::new(flow, registration).await;
        });
    }

    fn advance(&self, step: ChatGptHandoffStep) {
        match step {
            ChatGptHandoffStep::Installing(state) => {
                self.stage.set(Stage::Installing(Rc::new(state)));
            }
            ChatGptHandoffStep::Auth(state) => {
                if let Some(url) = sign_in_url(&state)
                    && !self.opened.replace(true)
                {
                    self.opener.open(url);
                }
                self.stage.set(Stage::Authorizing(Rc::new(*state)));
            }
        }
    }

    async fn link(&self) {
        let Some((handoff, transfer)) = self
            .attempt
            .borrow()
            .as_ref()
            .and_then(|attempt| Some((attempt.handoff.clone(), attempt.transfer.clone()?)))
        else {
            return;
        };
        let serial = self.serial.get();
        self.error.set(None);
        self.stage.set(Stage::Linking);
        let linked = handoff.link(transfer).await;
        if self.serial.get() != serial {
            // The view left meanwhile, so no row can say how it went.
            if let Err(error) = linked
                && !notify(&error)
                && !matches!(error, ClientError::DeliveryUnknown)
            {
                toast_manager().add(ToastOptions {
                    variant: Variant::Error,
                    title: Text::client_key("Could not link the ChatGPT account"),
                    description: Some(Text::content(error.to_string())),
                    ..Default::default()
                });
            }
            return;
        }
        match linked {
            Ok(()) => {
                self.attempt.take();
                self.stage.set(Stage::Linked);
            }
            Err(ClientError::SessionChanged) => self.fail(ClientError::SessionChanged),
            Err(error) => {
                if let Some(attempt) = self.attempt.borrow_mut().as_mut() {
                    attempt.lost = matches!(error, ClientError::DeliveryUnknown);
                }
                self.report(error);
                self.stage.set(Stage::NotLinked);
            }
        }
    }

    pub(crate) fn retry(self: &Rc<Self>) {
        if self.stage.get_untracked() != Stage::NotLinked {
            return;
        }
        let Some(registration) = self.attempt.borrow_mut().as_mut().map(|attempt| {
            let (abort, registration) = AbortHandle::new_pair();
            attempt.abort = abort;
            registration
        }) else {
            return;
        };
        // Leave `NotLinked` before the task runs, so a second press starts nothing.
        self.stage.set(Stage::Linking);
        let this = self.clone();
        self.tasks.spawn(async move {
            let _ = Abortable::new(this.link(), registration).await;
        });
    }

    pub(crate) fn cancel(self: &Rc<Self>) {
        let install = match self.stage.get_untracked() {
            Stage::Installing(state) if installing(&state) => state.operation_id.clone(),
            _ => None,
        };
        let key = self.key.get_untracked();
        let Some(attempt) = self.attempt.take() else {
            return self.reset();
        };
        attempt.abort.abort();
        self.reset();
        if let (Some(operation), Some(key)) = (install, key) {
            let stopped = attempt.handoff.cancel_install(operation);
            let (this, serial) = (self.clone(), self.serial.get());
            self.tasks.spawn(async move {
                let Err(error) = stopped.await else {
                    return;
                };
                if notify(&error) {
                    return;
                }
                // The row gets it only if nothing has started or ended since, and still shows.
                let shown = this.views.borrow().contains(&key);
                if shown && this.serial.get() == serial {
                    this.key.set(Some(key));
                    this.error.set(Some(error.to_string()));
                }
            });
        }
    }

    /// Ends the attempt with the failure on screen, or as the stale-session notice.
    fn fail(&self, error: ClientError) {
        self.attempt.take();
        self.stage.set(Stage::Idle);
        self.report(error);
    }

    fn report(&self, error: ClientError) {
        let shown = (!notify(&error)).then(|| error.to_string());
        self.error.set(shown);
    }

    /// What the account row says while a sign-in is under way.
    pub(crate) fn description(&self, stage: &Stage) -> Option<String> {
        let browser = || t("Finish signing in in your browser.");
        Some(match stage {
            Stage::Idle => return None,
            Stage::Installing(state) if installing(state) => install_description(state),
            Stage::Starting | Stage::Installing(_) | Stage::NotLinked => browser(),
            Stage::Authorizing(state) => {
                match chatgpt_account_email(state, &self.method.borrow())
                    .filter(|_| state.phase == ProviderAuthPhase::Waiting)
                {
                    Some(email) => tr(
                        "Continue as {email} on OpenAI.",
                        &[("email", Value::Text(email.into()))],
                    ),
                    None => state.message.as_deref().map_or_else(browser, t),
                }
            }
            Stage::Linking | Stage::Linked => t("Finishing sign-in..."),
        })
    }

    /// What the welcome card says while a sign-in is under way.
    pub(crate) fn card_description(&self, stage: &Stage) -> Option<String> {
        match stage {
            Stage::Starting => Some(t("Complete sign-in in your browser.")),
            Stage::Authorizing(state)
                if matches!(
                    state.phase,
                    ProviderAuthPhase::Starting | ProviderAuthPhase::Waiting
                ) =>
            {
                Some(t("Complete sign-in in your browser."))
            }
            stage => self.description(stage),
        }
    }

    /// The buttons of a sign-in under way. `onboarding` keeps TypeScript's card wording.
    pub(crate) fn controls(self: &Rc<Self>, stage: &Stage, onboarding: bool) -> AnyElement {
        let mut row = view().app_class(tw("flex min-w-0 flex-row flex-wrap items-center gap-1.5"));
        let cancel = {
            let this = self.clone();
            move || {
                let this = this.clone();
                press("Cancel", ButtonVariant::Ghost, false, move || this.cancel())
            }
        };
        match stage {
            Stage::Idle => {}
            Stage::Installing(state) if installing(state) => {
                if onboarding {
                    row = row.child(press("Setting up...", ButtonVariant::Outline, true, || {}));
                }
                row = row.child(cancel());
            }
            Stage::Starting | Stage::Installing(_) => {
                let label = if onboarding {
                    "Open sign-in page"
                } else {
                    "Signing in..."
                };
                row = row
                    .child(press(label, ButtonVariant::Outline, true, || {}))
                    .child(cancel());
            }
            Stage::Authorizing(state) => {
                let waiting = state.phase == ProviderAuthPhase::Waiting;
                let label = if waiting || onboarding {
                    "Open sign-in page"
                } else {
                    "Signing in..."
                };
                let url = sign_in_url(state);
                let opener = self.opener.clone();
                row = row
                    .child(press(
                        label,
                        ButtonVariant::Outline,
                        url.is_none(),
                        move || {
                            if let Some(url) = &url {
                                opener.open(url.clone());
                            }
                        },
                    ))
                    .child(cancel());
            }
            Stage::Linking | Stage::Linked => {
                row = row.child(press(
                    "Finishing sign-in...",
                    ButtonVariant::Outline,
                    true,
                    || {},
                ));
            }
            Stage::NotLinked => {
                let this = self.clone();
                row = row
                    .child(press(
                        "Retry connection",
                        ButtonVariant::Outline,
                        false,
                        move || this.retry(),
                    ))
                    .child(cancel());
            }
        }
        row.into_element()
    }

    /// Asks which saved account to reconnect. `select` is called with the chosen auth method;
    /// bind its sign-in now, so a reconnect while the dialog is open refuses it.
    pub(crate) fn pick_account(
        &self,
        key: Key,
        accounts: Vec<(String, String)>,
        select: impl Fn(String) + 'static,
    ) {
        self.pick_account_with(key, accounts, select, None);
    }

    /// [`Self::pick_account`] that can also remove a saved account.
    pub(crate) fn pick_account_with(
        &self,
        key: Key,
        accounts: Vec<(String, String)>,
        select: impl Fn(String) + 'static,
        removal: Option<AccountRemoval>,
    ) {
        self.picker.set(Some(Shared(Rc::new(Picker {
            key,
            accounts,
            select: Rc::new(select),
            removal,
        }))));
        self.picker_open.set(true);
    }
}

pub(crate) const CHANGE_ACCOUNT: &str = "chatgpt-change-account";

/// Raises the toast a failed command needs wherever the user is by now. True when the toast
/// says it all.
fn notify(error: &ClientError) -> bool {
    if crate::ui::toast::report_session_refusal(error) {
        return true;
    }
    if matches!(error, ClientError::DeliveryUnknown) {
        crate::ui::toast::show_unknown_delivery();
    }
    false
}

/// The "Reconnect ChatGPT" dialog; mount once where the screen keeps its dialogs.
pub(crate) fn account_picker(sign_in: Rc<SignIn>) -> AnyElement {
    use crate::ui::dialog::{
        MaxWidth, PopupOptions, dialog, dialog_description, dialog_popup, dialog_title,
    };
    let (open, picker) = (sign_in.picker_open, sign_in.picker);
    dialog(open, move |state| {
        dialog_popup(
            state,
            PopupOptions {
                max_width: MaxWidth::Md,
                ..Default::default()
            },
            move || {
                let Some(Shared(picker)) = picker.get_untracked() else {
                    return view().into_element();
                };
                // The saved accounts as listed now: a removed one leaves the list.
                let listed = {
                    let picker = picker.clone();
                    computed(move || match &picker.removal {
                        Some(removal) => (removal.accounts)(),
                        None => picker
                            .accounts
                            .iter()
                            .map(|(id, name)| (id.clone(), name.clone(), false))
                            .collect(),
                    })
                };
                // ChatGptAccountPicker's `disabled`: while a removal or sign-in request is on
                // its way, neither the accounts nor Continue take a choice.
                let busy = picker.removal.as_ref().map(|removal| removal.busy);
                let disabled = move || busy.is_some_and(|busy| busy.get());
                let chosen = signal(None::<String>);
                // ChatGptAccountPicker's selectedMethodId: the choice while it is listed, else
                // the first account, else a different account.
                let selected = computed(move || {
                    let accounts = listed.get();
                    match chosen.get() {
                        Some(id) if id == CHANGE_ACCOUNT => id,
                        Some(id) if accounts.iter().any(|(listed, ..)| *listed == id) => id,
                        _ => accounts
                            .first()
                            .map_or_else(|| CHANGE_ACCOUNT.to_owned(), |(id, ..)| id.clone()),
                    }
                });
                let rows = region(
                    move || listed.get(),
                    move |accounts| {
                        let options = accounts
                            .into_iter()
                            .map(|(id, name, _)| (id, name))
                            .chain([(CHANGE_ACCOUNT.to_owned(), t("Use a different account"))]);
                        let mut rows = view().app_class(tw("flex flex-col gap-3"));
                        for (id, name) in options {
                            let (checked, select) = (id.clone(), id);
                            rows = rows.child(
                                view()
                                    .app_class(tw(
                                        "flex flex-row items-center gap-3 rounded-lg border px-3 py-3",
                                    ))
                                    .child(radio(
                                        SharedString::from(name.clone()),
                                        ControlState {
                                            checked: Prop::bind(move || {
                                                selected.with(|id| *id == checked)
                                            }),
                                            disabled: Prop::bind(disabled),
                                            ..Default::default()
                                        },
                                        move |_| chosen.set(Some(select.clone())),
                                    ))
                                    .child(text(name).app_class(tw("min-w-0 text-sm font-medium"))),
                            );
                        }
                        rows
                    },
                );
                let removal = picker.removal.clone().map(|removal| {
                    let (error, busy) = (removal.error, removal.busy);
                    let removable = computed(move || {
                        let id = selected.get();
                        listed.with(|accounts| {
                            accounts
                                .iter()
                                .any(|(listed, _, removable)| *listed == id && *removable)
                        })
                    });
                    view()
                        .child(region(
                            move || error.get(),
                            |error| {
                                error.map(|error| {
                                    text(error)
                                        .role(AccessibilityRole::Alert)
                                        .app_class(tw("text-sm text-destructive"))
                                })
                            },
                        ))
                        .child(region(
                            move || removable.get(),
                            move |removable| {
                                let remove = removal.remove.clone();
                                removable.then(|| {
                                    button(
                                        ButtonContent::Label(t("Remove connection")),
                                        ButtonVariant::Ghost,
                                        ButtonSize::Xs,
                                        move || busy.get() || !removal.allowed,
                                        move || remove(selected.get_untracked()),
                                    )
                                })
                            },
                        ))
                });
                let select = picker.select.clone();
                view()
                    .app_class(tw("flex flex-col gap-3 px-6 py-4"))
                    .child(dialog_title(state, || "Reconnect ChatGPT".into()))
                    .child(dialog_description(state, || {
                        "On OpenAI, sign in with the account you choose here.".into()
                    }))
                    .child(radio_group("ChatGPT account to connect", rows))
                    .child(removal)
                    .child(button(
                        ButtonContent::Label(t("Continue with ChatGPT")),
                        ButtonVariant::Default,
                        ButtonSize::Xs,
                        disabled,
                        move || {
                            open.set(false);
                            select(selected.get_untracked());
                        },
                    ))
                    .into_element()
            },
        )
    })
    .into_element()
}

fn press(
    label: &'static str,
    variant: ButtonVariant,
    disabled: bool,
    run: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(t(label)),
        variant,
        ButtonSize::Xs,
        move || disabled,
        run,
    )
    .into_element()
}

/// The page to open while the sign-in waits for the browser.
fn sign_in_url(state: &ProviderAuthState) -> Option<String> {
    if state.phase != ProviderAuthPhase::Waiting {
        return None;
    }
    match state.interaction.as_ref().and_then(Option::as_ref) {
        Some(ProviderAuthInteraction::Browser { url, .. }) => Some(url.0.clone()),
        _ => state.authorization_url.clone(),
    }
}

fn installing(state: &ProviderInstallState) -> bool {
    matches!(
        state.phase,
        ProviderInstallPhase::Downloading
            | ProviderInstallPhase::Extracting
            | ProviderInstallPhase::Verifying
    )
}

fn install_description(state: &ProviderInstallState) -> String {
    let megabytes = |bytes: u64| Value::Text(format!("{:.1}", bytes as f64 / 1_000_000.0));
    match state.phase {
        ProviderInstallPhase::Downloading => match state.total_bytes {
            Some(total) => tr(
                "Downloading {downloaded} of {total} MB.",
                &[
                    ("downloaded", megabytes(state.downloaded_bytes)),
                    ("total", megabytes(total)),
                ],
            ),
            None => tr(
                "Downloading {downloaded} MB.",
                &[("downloaded", megabytes(state.downloaded_bytes))],
            ),
        },
        ProviderInstallPhase::Extracting => t("Installing Codex."),
        _ => t("Checking Codex."),
    }
}
