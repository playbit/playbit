//! Durable personal-volume consent. Local owners retain their captured ceiling.
use super::*;
use crate::store::PersonalVolumeGrant;

impl Engine {
    fn require_personal_volume_target(&self, session: &str) -> Result<()> {
        let store = &self.services.store;
        match store.catalog_session(session) {
            Ok(_) => Ok(()),
            // The invitation UI can save consent after receiving its envelope, before Join.
            Err(crate::store::Error::NotFound(_)) => {
                if store.pending_invitation_preview(session)?.received.is_some() {
                    Ok(())
                } else {
                    Err("Cannot select volumes before receiving the session invitation".into())
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn select_personal_volumes(
        &mut self,
        session: &str,
        grants: Vec<PersonalVolumeGrant>,
    ) -> Result<()> {
        let _timing = crate::trace::Span::new("engine.personal.select");
        self.require_personal_volume_target(session)?;
        self.services.store.select_personal_volumes(session, grants)?;
        // Scoped store history and instance events deliver the actual commit.
        // Current authority fences removed scopes without a network ACK.
        Ok(())
    }

    pub(super) fn add_personal_volumes(
        &mut self,
        session: &str,
        grants: Vec<PersonalVolumeGrant>,
    ) -> Result<()> {
        let _timing = crate::trace::Span::new("engine.personal.select");
        self.require_personal_volume_target(session)?;
        self.services.store.add_personal_volumes(session, grants)?;
        // The same scoped store history and instance events observe this commit.
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "Exercise the pre-join volume chooser with a received invitation."
)]
mod tests {
    use super::*;

    #[test]
    fn received_invitation_accepts_personal_volumes_before_join() {
        let source = tempfile::tempdir().unwrap();
        let owner = crate::store::LocalStore::open(source.path()).unwrap();
        let root = owner.create_volume("Shared", true).unwrap();
        let build = crate::identifier::encode(&[13; 32]);
        let app =
            crate::package::AppIdentity { publisher: owner.account().id, app_id: "test".into() };
        let session = owner
            .create_session(
                &app,
                crate::store::BuildSelector::Exact { build_id: build.clone() },
                &build,
                root.id,
            )
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(directory.path()).unwrap();
        let store = engine.services.store.clone();
        let channel = engine.channel();
        let grant = PersonalVolumeGrant {
            volume: store.create_volume("My notes", false).unwrap().id,
            write: false,
        };
        let select = || Request::SelectPersonalVolumes {
            session: session.id.clone(),
            grants: vec![grant.clone()],
        };
        store
            .preview_desktop_invitation(&owner.invitation(&session.id, channel).unwrap(), channel)
            .unwrap();
        assert!(engine.dispatch_reply(select()).is_err());
        store
            .receive_invitation(&session.id, &owner.session_envelope(&session.id).unwrap())
            .unwrap();
        store.retain_desktop_invitation(&session.id).unwrap();
        assert!(store.catalog_session(&session.id).is_err());
        assert!(matches!(
            engine.dispatch_reply(select()).unwrap(),
            reply::Reply::PersonalVolumesSelected { personal_volumes_selected: true }
        ));
        assert_eq!(store.personal_volume_grants(&session.id).unwrap(), Some(vec![grant]));
    }
}
