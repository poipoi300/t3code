//! The client settings (every screen's, the composer's presentation among them); server model
//! preferences stay remote.
use super::send::Changes;
use crate::{
    ClientError,
    persistence::{Record, decode_record},
    platform::{Platform, PlatformEvent, StorageArea, StorageKey},
    services::resources::LocalLimiter,
};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use t3_contracts::settings::ClientSettingsSchema;

/// Whether the stored client settings have been read (TS `ClientSettingsHydrationStatus`).
/// Until `Ready`, [`ComposerPreferences::snapshot`] holds the defaults, not the user's settings,
/// so an unset field there means "not read yet", never "never set" (a first run, say).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsHydration {
    Pending,
    Ready,
    /// The first read failed ([`ComposerPreferences::error`]); [`ComposerPreferences::retry`].
    Failed,
    Retrying,
}

pub struct ComposerPreferences<P: Platform> {
    platform: Rc<P>,
    settings: RefCell<Rc<ClientSettingsSchema>>,
    error: RefCell<Option<Rc<ClientError>>>,
    hydration: Cell<SettingsHydration>,
    changes: Changes,
    storage: LocalLimiter,
}
struct RestoreSnapshot<'a> {
    settings: &'a RefCell<Rc<ClientSettingsSchema>>,
    changes: &'a Changes,
    prior: Option<Rc<ClientSettingsSchema>>,
}

impl Drop for RestoreSnapshot<'_> {
    fn drop(&mut self) {
        if let Some(prior) = self.prior.take() {
            self.settings.replace(prior);
            self.changes.notify();
        }
    }
}

fn key() -> StorageKey {
    StorageKey::new("client-settings", None, "t3code:client-settings:v1")
}
impl<P: Platform + 'static> ComposerPreferences<P> {
    pub fn new(platform: Rc<P>) -> Self {
        Self {
            platform,
            settings: RefCell::new(Rc::new(Default::default())),
            error: RefCell::new(None),
            hydration: Cell::new(SettingsHydration::Pending),
            changes: Changes::default(),
            storage: LocalLimiter::new(1),
        }
    }
    /// Whether [`Self::snapshot`] is the stored settings yet; [`Self::changes`] fires when it moves.
    pub fn hydration(&self) -> SettingsHydration {
        self.hydration.get()
    }
    /// Reads the stored settings again after the first read failed (the web's Retry); the outcome
    /// is [`Self::hydration`] and [`Self::error`].
    pub async fn retry(&self) {
        if self.hydration.get() == SettingsHydration::Ready {
            return;
        }
        self.set_hydration(SettingsHydration::Retrying);
        if let Err(error) = self.load().await {
            self.failed(error);
        }
    }
    fn set_hydration(&self, hydration: SettingsHydration) {
        if self.hydration.replace(hydration) != hydration {
            self.changes.notify();
        }
    }
    /// A read failed: hydrated settings stay hydrated (a later reload failing does not unread them).
    fn failed(&self, error: ClientError) {
        *self.error.borrow_mut() = Some(Rc::new(error));
        if self.hydration.get() != SettingsHydration::Ready {
            self.hydration.set(SettingsHydration::Failed);
        }
        self.changes.notify();
    }
    pub fn snapshot(&self) -> Rc<ClientSettingsSchema> {
        self.settings.borrow().clone()
    }
    pub fn error(&self) -> Option<Rc<ClientError>> {
        self.error.borrow().clone()
    }
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        self.changes.subscribe()
    }
    pub async fn update(
        &self,
        edit: impl FnOnce(&mut ClientSettingsSchema),
    ) -> Result<(), ClientError> {
        self.update_checked(|settings| {
            edit(settings);
            Ok(())
        })
        .await
    }

    pub(crate) async fn update_checked(
        &self,
        edit: impl FnOnce(&mut ClientSettingsSchema) -> Result<(), ClientError>,
    ) -> Result<(), ClientError> {
        self.save(true, edit).await
    }

    /// The Welcome screen may close as soon as the completion date becomes visible.
    pub(crate) async fn complete_onboarding(&self, date: String) -> Result<(), ClientError> {
        self.save(false, |settings| {
            settings.onboarding_completed_at.get_or_insert(date);
            Ok(())
        })
        .await
    }

    async fn save(
        &self,
        optimistic: bool,
        edit: impl FnOnce(&mut ClientSettingsSchema) -> Result<(), ClientError>,
    ) -> Result<(), ClientError> {
        use crate::platform::{StorageCondition, StorageTransaction, StorageWrite};
        let _lease = self.storage.acquire().await;
        let prior_bytes = self.platform.get(StorageArea::Ordinary, key()).await?;
        // Merge the exact record used as the CAS condition, including edits from another window.
        let mut next = match prior_bytes.as_deref() {
            None => ClientSettingsSchema::default(),
            Some(bytes) => {
                decode_record::<ClientSettingsSchema>(bytes, &key(), 1)
                    .map_err(|e| ClientError::InvalidPayload(e.to_string()))?
                    .payload
            }
        };
        edit(&mut next)?;
        let next = Rc::new(next);
        let value = serde_json::to_vec(&Record::new(
            "client-settings",
            None,
            key().record,
            1,
            next.as_ref(),
        ))?;
        let mut rollback = RestoreSnapshot {
            settings: &self.settings,
            changes: &self.changes,
            prior: optimistic.then(|| self.settings.replace(next.clone())),
        };
        if optimistic {
            self.changes.notify();
        }
        let written = self
            .platform
            .transaction(StorageTransaction {
                conditions: vec![StorageCondition {
                    area: StorageArea::Ordinary,
                    key: key(),
                    expected: prior_bytes,
                }],
                ordinary: vec![StorageWrite {
                    key: key(),
                    value: Some(value),
                }],
                secure: vec![],
            })
            .await;
        match written {
            Ok(true) => {
                rollback.prior = None;
                let had_error = self.error.borrow_mut().take().is_some();
                let hydrated =
                    self.hydration.replace(SettingsHydration::Ready) != SettingsHydration::Ready;
                if !optimistic {
                    *self.settings.borrow_mut() = next;
                }
                if hydrated || had_error || !optimistic {
                    self.changes.notify();
                }
                Ok(())
            }
            Err(error) => Err(error.into()),
            Ok(false) => Err(ClientError::InvalidPayload(
                "Client settings changed concurrently; try again.".into(),
            )),
        }
    }
    pub async fn load(&self) -> Result<(), ClientError> {
        let _lease = self.storage.acquire().await;
        let settings = match self.platform.get(StorageArea::Ordinary, key()).await? {
            None => ClientSettingsSchema::default(),
            Some(bytes) => {
                let record: Record<ClientSettingsSchema> = decode_record(&bytes, &key(), 1)
                    .map_err(|e| ClientError::InvalidPayload(e.to_string()))?;
                record.payload
            }
        };
        if **self.settings.borrow() != settings {
            *self.settings.borrow_mut() = Rc::new(settings);
        }
        *self.error.borrow_mut() = None;
        self.hydration.set(SettingsHydration::Ready);
        self.changes.notify();
        Ok(())
    }
    pub fn run(self: Rc<Self>) -> LocalBoxFuture<'static, ()> {
        async move {
            if let Err(error) = self.load().await {
                self.failed(error);
            }
            let mut events = self.platform.events();
            while let Some(event) = events.next().await {
                if matches!(event, PlatformEvent::StorageChanged(ref changed) if *changed == key())
                    && let Err(error) = self.load().await
                {
                    self.failed(error);
                }
            }
        }
        .boxed_local()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::platform::{Storage, StorageWrite};
    use crate::testing::FakePlatform;
    use futures::executor::block_on;

    fn stored(platform: &FakePlatform, bytes: Vec<u8>) {
        block_on(platform.write(
            StorageArea::Ordinary,
            vec![StorageWrite {
                key: key(),
                value: Some(bytes),
            }],
        ))
        .unwrap();
    }

    fn completed_on(date: &str) -> Vec<u8> {
        let settings = ClientSettingsSchema {
            onboarding_completed_at: Some(date.into()),
            ..Default::default()
        };
        serde_json::to_vec(&Record::new(
            "client-settings",
            None,
            key().record,
            1,
            &settings,
        ))
        .unwrap()
    }

    fn first_run_fixture() -> (
        futures::executor::LocalPool,
        FakePlatform,
        crate::composition::ClientRuntime<FakePlatform>,
    ) {
        use futures::task::LocalSpawnExt;
        let pool = futures::executor::LocalPool::new();
        let spawner = pool.spawner();
        let platform = FakePlatform::default();
        let runtime = crate::composition::ClientRuntime::new(
            platform.clone(),
            crate::ClientStore::default(),
            t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
            Rc::new(move |task| spawner.spawn_local(task).unwrap()),
        );
        (pool, platform, runtime)
    }

    #[test]
    fn first_run_keeps_welcome_open_until_completion_is_durable() {
        let (mut pool, platform, runtime) = first_run_fixture();
        let prefs = runtime.composer_preferences();
        pool.run_until(prefs.load()).unwrap();
        let release = platform.defer_transaction();
        let first_run = runtime.first_run();
        let mut complete = Box::pin(first_run.complete());
        assert!(complete.as_mut().now_or_never().is_none());
        pool.run_until_stalled();
        assert!(prefs.snapshot().onboarding_completed_at.is_none());
        release.send(()).unwrap();
        pool.run_until(complete).unwrap();
        assert!(prefs.snapshot().onboarding_completed_at.is_some());
    }

    #[test]
    fn first_run_completion_waits_for_an_inflight_settings_save() {
        let (mut pool, platform, runtime) = first_run_fixture();
        let prefs = runtime.composer_preferences();
        let release = platform.defer_transaction();
        let mut save = Box::pin(prefs.update(|settings| settings.confirm_thread_delete = false));
        assert!(save.as_mut().now_or_never().is_none());
        let first_run = runtime.first_run();
        let mut complete = Box::pin(first_run.complete());
        assert!(complete.as_mut().now_or_never().is_none());
        pool.run_until_stalled();
        release.send(()).unwrap();
        pool.run_until(save).unwrap();
        pool.run_until(complete).unwrap();
        pool.run_until(prefs.load()).unwrap();
        assert!(!prefs.snapshot().confirm_thread_delete);
        assert!(prefs.snapshot().onboarding_completed_at.is_some());
    }

    #[test]
    fn a_late_settings_save_cannot_overtake_an_older_waiter() {
        block_on(async {
            let platform = Rc::new(FakePlatform::default());
            let prefs = ComposerPreferences::new(platform.clone());
            let save = |name: &'static str| {
                Box::pin(prefs.update(move |settings| {
                    settings.browser_default_profile_id = name.into();
                }))
            };
            let release = platform.defer_transaction();
            let mut holder = save("holder");
            let mut first = save("first");
            let mut second = save("second");
            assert!(futures::poll!(&mut holder).is_pending());
            assert!(futures::poll!(&mut first).is_pending());
            assert!(futures::poll!(&mut second).is_pending());
            release.send(()).unwrap();
            holder.await.unwrap();
            let release = platform.defer_transaction();
            assert!(futures::poll!(&mut first).is_pending());
            let mut third = save("third");
            assert!(futures::poll!(&mut third).is_pending());
            release.send(()).unwrap();
            first.await.unwrap();
            let (latest, earlier) = futures::join!(third, second);
            earlier.unwrap();
            latest.unwrap();
            prefs.load().await.unwrap();
            assert_eq!(prefs.snapshot().browser_default_profile_id, "third");
        });
    }

    #[test]
    fn settings_read_nothing_until_loaded_and_say_so() {
        let platform = FakePlatform::default();
        stored(&platform, completed_on("2026-11-01T00:00:00.000Z"));
        let preferences = ComposerPreferences::new(Rc::new(platform));
        // Not loaded: the snapshot is the defaults, and the hydration says it is not the user's.
        assert_eq!(preferences.hydration(), SettingsHydration::Pending);
        assert_eq!(preferences.snapshot().onboarding_completed_at, None);
        block_on(preferences.load()).unwrap();
        assert_eq!(preferences.hydration(), SettingsHydration::Ready);
        assert_eq!(
            preferences.snapshot().onboarding_completed_at,
            Some("2026-11-01T00:00:00.000Z".into())
        );
    }

    #[test]
    fn a_failed_read_is_failed_until_a_retry_reads_it() {
        let platform = FakePlatform::default();
        stored(&platform, b"not a record".to_vec());
        let preferences = Rc::new(ComposerPreferences::new(Rc::new(platform.clone())));
        let mut driver = preferences.clone().run();
        let waker = futures::task::noop_waker();
        let _ = driver
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker));
        assert_eq!(preferences.hydration(), SettingsHydration::Failed);
        assert!(preferences.error().is_some());
        stored(&platform, completed_on("2026-11-02T00:00:00.000Z"));
        block_on(preferences.retry());
        assert_eq!(preferences.hydration(), SettingsHydration::Ready);
        assert!(preferences.error().is_none());
    }

    #[test]
    fn dropping_an_optimistic_save_restores_the_snapshot_and_notifies_observers() {
        block_on(async {
            let platform = Rc::new(FakePlatform::default());
            let prefs = ComposerPreferences::new(platform.clone());
            prefs.load().await.unwrap();
            let prior = prefs.snapshot();
            let mut changes = prefs.changes();
            assert_eq!(changes.next().now_or_never(), Some(Some(())));
            let release = platform.defer_transaction();
            let mut save = Box::pin(prefs.update(|settings| {
                settings.browser_default_profile_id = "optimistic".into();
            }));

            assert!(futures::poll!(&mut save).is_pending());
            assert_eq!(prefs.snapshot().browser_default_profile_id, "optimistic");
            assert_eq!(changes.next().now_or_never(), Some(Some(())));
            drop(save);

            assert_eq!(prefs.snapshot(), prior);
            assert_eq!(changes.next().now_or_never(), Some(Some(())));
            assert!(release.send(()).is_err());
            assert!(
                platform
                    .get(StorageArea::Ordinary, key())
                    .await
                    .unwrap()
                    .is_none()
            );
        });
    }

    #[test]
    fn the_first_optimistic_save_notifies_observers_when_hydration_finishes() {
        block_on(async {
            let platform = Rc::new(FakePlatform::default());
            let prefs = ComposerPreferences::new(platform.clone());
            let mut changes = prefs.changes();
            assert_eq!(changes.next().now_or_never(), Some(Some(())));
            let release = platform.defer_transaction();
            let mut save = Box::pin(prefs.update(|settings| {
                settings.browser_default_profile_id = "work".into();
            }));
            assert!(futures::poll!(&mut save).is_pending());
            assert_eq!(changes.next().now_or_never(), Some(Some(())));
            assert_eq!(prefs.hydration(), SettingsHydration::Pending);

            release.send(()).unwrap();
            save.await.unwrap();
            assert_eq!(changes.next().now_or_never(), Some(Some(())));
            assert_eq!(prefs.hydration(), SettingsHydration::Ready);
            assert_eq!(changes.next().now_or_never(), None);
        });
    }

    #[test]
    fn a_committed_optimistic_save_keeps_the_published_snapshot() {
        block_on(async {
            let prefs = ComposerPreferences::new(Rc::new(FakePlatform::default()));
            prefs.load().await.unwrap();
            prefs
                .update(|settings| settings.browser_default_profile_id = "work".into())
                .await
                .unwrap();
            assert_eq!(prefs.snapshot().browser_default_profile_id, "work");
        });
    }

    #[test]
    fn a_write_before_the_first_read_keeps_the_stored_settings() {
        let platform = FakePlatform::default();
        let saved = ClientSettingsSchema {
            onboarding_completed_at: Some("2026-11-01T00:00:00.000Z".into()),
            load_balancing_enabled: !ClientSettingsSchema::default().load_balancing_enabled,
            ..Default::default()
        };
        stored(
            &platform,
            serde_json::to_vec(&Record::new(
                "client-settings",
                None,
                key().record,
                1,
                &saved,
            ))
            .unwrap(),
        );
        let preferences = ComposerPreferences::new(Rc::new(platform.clone()));
        block_on(preferences.update(|settings| {
            settings.onboarding_completed_at = Some("2026-11-14T00:00:00.000Z".into());
        }))
        .unwrap();
        assert_eq!(preferences.hydration(), SettingsHydration::Ready);
        let reread = ComposerPreferences::new(Rc::new(platform));
        block_on(reread.load()).unwrap();
        assert_eq!(
            reread.snapshot().load_balancing_enabled,
            saved.load_balancing_enabled,
            "the stored setting the early write did not touch"
        );
        assert_eq!(
            reread.snapshot().onboarding_completed_at,
            Some("2026-11-14T00:00:00.000Z".into())
        );
    }
}
