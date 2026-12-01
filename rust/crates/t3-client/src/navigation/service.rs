use super::{AppUrlRequest, Location, app_path, normalize_app_path};
use crate::{
    ClientError,
    platform::{AppUrlChange, AppUrlChangeKind, Platform},
};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use std::{cell::Cell, rc::Rc};

#[derive(Clone)]
pub struct UrlClient<P> {
    platform: P,
    serial: Rc<futures::lock::Mutex<()>>,
}

impl<P: Platform + Clone + 'static> UrlClient<P> {
    pub fn new(platform: P) -> Self {
        Self {
            platform,
            serial: Rc::default(),
        }
    }

    pub fn launch_address(&self) -> LocalBoxFuture<'static, Result<Option<String>, ClientError>> {
        let platform = self.platform.clone();
        async move { Ok(platform.app_url().await?) }.boxed_local()
    }

    pub fn watch(&self) -> LocalBoxStream<'static, Result<AppUrlChange, ClientError>> {
        let client = self.clone();
        let changes = self.platform.app_url_changes();
        let redirect = Rc::new(Cell::new(None));
        changes
            .then(move |change| {
                let client = client.clone();
                let redirect = redirect.clone();
                async move {
                    let mut change = change?;
                    let snapshot = &mut change.snapshot;
                    let expected = redirect.take();
                    if change.kind == AppUrlChangeKind::Replace
                        && let Some((index, href, kind)) = expected
                        && snapshot.history_index == index
                        && snapshot.path == href
                    {
                        change.kind = kind;
                    }
                    let path = app_path(&snapshot.path)
                        .ok_or_else(|| ClientError::InvalidPayload("Invalid app URL.".into()))?;
                    let location = Location::resolve(&normalize_app_path(&path), snapshot.policy);
                    let href = location.href();
                    if href != snapshot.path {
                        // Only host-resolved snapshots are published, including redirect replacements.
                        client
                            .navigate(AppUrlRequest::Replace(href.clone()))
                            .await?;
                        // Canonicalizing an address does not change how history arrived there.
                        redirect.set(Some((snapshot.history_index, href, change.kind)));
                        return Ok(None);
                    }
                    Ok(Some(change))
                }
            })
            .filter_map(|result| async { result.transpose() })
            .boxed_local()
    }

    pub fn navigate(
        &self,
        request: AppUrlRequest,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let platform = self.platform.clone();
        let serial = self.serial.clone();
        async move {
            let _guard = serial.lock().await;
            let href = match &request {
                AppUrlRequest::Push(href) | AppUrlRequest::Replace(href) => Some(href),
                AppUrlRequest::CloseModal(
                    super::CloseModal::Push(href) | super::CloseModal::GoThenPush { href, .. },
                ) => Some(href),
                AppUrlRequest::Go(_) => None,
            };
            if href.is_some_and(|href| !href.starts_with('/') || href.starts_with("//")) {
                return Err(ClientError::InvalidPayload("Invalid app URL.".into()));
            }
            Ok(platform.navigate_app_url(request).await?)
        }
        .boxed_local()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "service_tests.rs"]
mod tests;
