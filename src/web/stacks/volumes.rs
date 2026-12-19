//! `POST /stacks/{name}/volumes/delete`: deleting one kept volume from the stack's danger zone
//! (ADR-0077 §7), once its podman name is typed as confirmation. The danger zone's rows are
//! built in `overview.rs` ([`VolumeView`](super::overview)); what may be deleted, and every
//! refusal, is the orchestrator's ([`Orchestrator::delete_volume`]).
//!
//! `GET /stacks/{name}/volumes/sizes` ([`VolumeSizes`]): the volumes' sizes on disk, which the
//! overview loads after it has rendered when the orchestrator's image inventory cache held none
//! (ADR-0078 §7), so a slow `system df` never delays the page. The answer replaces every size of
//! the overview out of band, found by the volume's name, and the placeholder that asked with one
//! that asks nothing, or with why the sizes could not be read: a 200 either way, as htmx swaps
//! no error.
//!
//! [`Orchestrator::delete_volume`]: crate::orchestrator::Orchestrator::delete_volume

use askama::Template;
use axum::Extension;
use axum::extract::{Form, Path};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::overview::{VolumeSize, VolumeView};
use super::{Outcome, StackView, Stacks};
use crate::orchestrator::{ImageInventory, VolumeDeletion};
use crate::web::auth::Session;
use crate::web::pages::Page;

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

impl Stacks {
    /// `GET /stacks/{name}/volumes/sizes`: the sizes of the stack's volumes, from the image
    /// inventory's cache or one read of podman's disk usage.
    pub async fn volume_sizes(
        Extension(stacks): Extension<Stacks>,
        Path(name): Path<String>,
    ) -> Response {
        let status = match stacks.find(&name).await {
            Ok(status) => status,
            Err(outcome) => return outcome.into_response(),
        };
        let (volumes, inventory) =
            tokio::join!(stacks.0.stack_volumes(&name), stacks.0.inventory());
        let volumes = match volumes {
            Ok(volumes) => volumes,
            Err(err) => return Outcome::from(err).into_response(),
        };
        let names: Vec<String> = VolumeView::all(&status, volumes)
            .into_iter()
            .map(|volume| volume.name)
            .collect();
        let sizes = inventory.map_err(|err| {
            tracing::warn!(stack = %name, error = %err, "cannot read the volumes' sizes");
            err.to_string()
        });
        Page(VolumeSizes::new(&names, sizes.as_deref())).into_response()
    }
}

/// `GET /stacks/{name}/volumes/sizes`: each volume's size, swapped out of band into every place
/// the overview shows it, or why the sizes could not be read.
#[derive(Debug, Template)]
#[template(path = "stack_volume_sizes.html")]
pub struct VolumeSizes {
    /// The podman name and size of every volume of the stack, or the error.
    sizes: Result<Vec<(String, VolumeSize)>, String>,
}

impl VolumeSizes {
    /// The route, as the router names it.
    pub const PATH: &str = "/stacks/{name}/volumes/sizes";

    /// Where the overview of `stack` loads its volumes' sizes from.
    pub fn url(stack: &str) -> String {
        format!("{}/volumes/sizes", StackView::url(stack))
    }

    /// The sizes of the volumes `names` in `inventory`, or why it could not be read.
    fn new(names: &[String], inventory: Result<&ImageInventory, &String>) -> Self {
        Self {
            sizes: inventory
                .map(|inventory| {
                    names
                        .iter()
                        .map(|name| (name.clone(), VolumeSize::of(name, inventory)))
                        .collect()
                })
                .map_err(String::clone),
        }
    }
}
