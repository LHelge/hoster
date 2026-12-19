//! `POST /stacks/{name}/volumes/delete`: deleting one kept volume from the stack's danger zone
//! (ADR-0077 §7), once its podman name is typed as confirmation. The danger zone's rows are
//! built in `overview.rs` ([`VolumeView`](super::overview)); what may be deleted, and every
//! refusal, is the orchestrator's ([`Orchestrator::delete_volume`]).
//!
//! [`Orchestrator::delete_volume`]: crate::orchestrator::Orchestrator::delete_volume

use axum::Extension;
use axum::extract::{Form, Path};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::{Outcome, StackView, Stacks};
use crate::orchestrator::VolumeDeletion;
use crate::web::auth::Session;

/// The form of one kept volume's row.
#[derive(Deserialize)]
pub struct VolumeForm {
    /// The podman name of the volume to delete, `hoster-<stack>-<volume>`.
    #[serde(default)]
    volume: String,
    /// The same name, typed.
    #[serde(default)]
    confirm: String,
}

impl Stacks {
    /// `POST /stacks/{name}/volumes/delete`: deletes the kept volume of the form once its name
    /// is typed as confirmation, and says what came of it.
    pub async fn delete_volume(
        Extension(stacks): Extension<Stacks>,
        Extension(session): Extension<Session>,
        Path(name): Path<String>,
        Form(form): Form<VolumeForm>,
    ) -> Response {
        let volume = form.volume.trim();
        let confirmation = form.confirm.trim();
        if volume.is_empty() || confirmation != volume {
            return Outcome::error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Type the volume's name, {volume}, to delete it."),
            )
            .into_response();
        }
        let deleted = stacks
            .0
            .delete_volume(&name, volume, confirmation, &session.login().into())
            .await;
        let danger = format!("{}#danger", StackView::url(&name));
        match deleted {
            Ok(VolumeDeletion::Deleted) => {
                Outcome::success(format!("Deleted volume {volume} and its data."))
                    .with_link(danger, "Reload the danger zone")
            }
            Ok(VolumeDeletion::AlreadyGone) => Outcome::success(format!(
                "Volume {volume} was already gone; nothing was deleted."
            ))
            .informing()
            .with_link(danger, "Reload the danger zone"),
            Err(err) => Outcome::from(err),
        }
        .into_response()
    }
}
