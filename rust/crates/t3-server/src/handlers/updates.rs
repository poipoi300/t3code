use crate::{registry::HandlerRegistry, services::Domains};
use t3_contracts::rpc::*;

pub fn register_with(registry: &mut HandlerRegistry, domains: &Domains) -> crate::Result<()> {
    #[cfg(feature = "local-services")]
    if let Some(updates) = domains.get::<t3_host::self_update::ServerSelfUpdate>() {
        let unary = updates.clone();
        registry.register::<WsServerUpdateServerRpc, _, _>(move |_, input| {
            let unary = unary.clone();
            async move { unary.update(input).await.map_err(update_failure) }
        })?;
        registry.register_stream::<WsServerUpdateServerWithProgressRpc, _, _, _>(
            move |_, input| {
                let updates = updates.clone();
                async move {
                    let mut events = updates.update_with_progress(input);
                    Ok(async_stream::stream! {
                        while let Some(event) = events.recv().await {
                            yield event.map_err(update_failure);
                        }
                    })
                }
            },
        )?;
        return Ok(());
    }
    let _ = domains;
    registry.unimplemented::<WsServerUpdateServerRpc>()?;
    registry.unimplemented::<WsServerUpdateServerWithProgressRpc>()
}

#[cfg(feature = "local-services")]
fn update_failure(
    error: t3_contracts::server::ServerSelfUpdateError,
) -> crate::registry::Failure<WsServerUpdateServerError> {
    crate::registry::Failure::Typed(WsServerUpdateServerError::ServerSelfUpdateError(Box::new(
        error,
    )))
}
