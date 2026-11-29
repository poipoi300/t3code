//! T3 Connect account and relay UI.

use crate::{
    i18n::{Value, tr},
    ui::confirm::{
        ConfirmDialogInitialFocus, ConfirmDialogOptions, Confirmation, request_confirm_dialog,
    },
};
use t3_client::relay::RelayRouteReview;

pub(crate) fn confirm_relay_route(review: &RelayRouteReview) -> Option<Confirmation> {
    let message = tr(
        "Add this T3 Connect environment?\nName {name}\nEnvironment ID {environment}\nRelay {relay}\nHTTP endpoint {http}\nWebSocket endpoint {socket}",
        &[
            ("name", Value::Text(review.label().to_owned())),
            (
                "environment",
                Value::Text(review.environment_id().0.clone()),
            ),
            ("relay", Value::Text(review.relay_origin().to_owned())),
            ("http", Value::Text(review.http_origin().to_owned())),
            ("socket", Value::Text(review.socket_origin().to_owned())),
        ],
    );
    request_confirm_dialog(
        message,
        Some(ConfirmDialogOptions {
            initial_focus: Some(ConfirmDialogInitialFocus::Cancel),
            ..Default::default()
        }),
    )
}
