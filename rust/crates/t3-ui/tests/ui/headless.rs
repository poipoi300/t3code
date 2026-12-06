//! Render deadlines for the shared headless integration test binary.

use std::{
    ops::{Deref, DerefMut},
    time::Duration,
};

use crate::upstream_nsh_testing::{Headless as NshHeadless, Screen, WAIT as MANUAL_WAIT};
use nsh_engine::EngineConfig;

/// A hang deadline for headless renders and other wall-clock waits.
pub(super) const REAL_WAIT: Duration = Duration::from_secs(30);

pub struct Headless(NshHeadless);

impl Headless {
    pub fn start(config: EngineConfig) -> std::io::Result<Self> {
        NshHeadless::start(config).map(Self)
    }

    pub fn start_with_link(config: EngineConfig, url: &str) -> std::io::Result<Self> {
        NshHeadless::start_with_link(config, url).map(Self)
    }

    pub fn start_at_page(config: EngineConfig, url: &str) -> std::io::Result<Self> {
        NshHeadless::start_at_page(config, url).map(Self)
    }

    pub fn wait_for(&mut self, selector: &str) -> Result<(), String> {
        self.0.wait_for_within(selector, self.wait_budget())
    }

    pub fn wait_for_gone_default(&mut self, selector: &str) -> Result<(), String> {
        self.0.wait_for_gone(selector, self.wait_budget())
    }

    pub fn wait_until_default(
        &mut self,
        what: &str,
        done: impl Fn(&Screen) -> bool,
    ) -> Result<(), String> {
        self.0.wait_until(what, self.wait_budget(), done)
    }

    fn wait_budget(&self) -> Duration {
        if self.0.clock().is_manual() {
            MANUAL_WAIT
        } else {
            REAL_WAIT
        }
    }

    pub fn first_render(&mut self) -> Result<(), String> {
        // NSH's first_render fixes its deadline at 5 s. Wait for the actual batch first,
        // then let NSH settle and handle any dialogs, picks and errors as usual.
        if self.0.applied() == 0 && self.0.next_batch(REAL_WAIT).is_none() {
            self.0.next_change(Duration::ZERO)?;
            return Err(format!(
                "the app rendered nothing in {} s",
                REAL_WAIT.as_secs()
            ));
        }
        self.0.first_render()
    }
}

impl Deref for Headless {
    type Target = NshHeadless;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Headless {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
