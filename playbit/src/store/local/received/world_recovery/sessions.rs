use super::*;

impl LocalStore {
    pub(super) fn restore_world_capabilities(
        &self,
        tx: &mut kvdb::WriteTxn<'_, RedbStorage>,
        volume: &Volume,
        credentials: &Credentials,
        scope: &AppScope,
    ) -> Result<()> {
        let previous = self.credentials(volume.id)?;
        self.restore_world_sessions(tx, volume, &previous, credentials)?;
        tx.put(
            recovery_catalog::world_handoff_key(volume.id).as_bytes(),
            &recovery_catalog::world_handoff_digest(
                self.account.id,
                volume.id,
                &previous,
                credentials,
            ),
        )?;
        self.queue_account_record(
            tx,
            &crate::store::account::Record::HostedVolume {
                volume: volume.clone(),
                credentials: credentials.clone(),
                scope: scope.clone(),
            },
        )?;
        tx.put(format!("volume/{}", volume.id).as_bytes(), &encode(volume)?)?;
        tx.put(format!("credentials/{}", volume.id).as_bytes(), &encode(credentials)?)?;
        Ok(())
    }

    fn restore_world_sessions(
        &self,
        tx: &mut kvdb::WriteTxn<'_, RedbStorage>,
        volume: &Volume,
        previous: &Credentials,
        canonical: &Credentials,
    ) -> Result<()> {
        let profile = self.metadata.begin_read()?;
        for row in profile.iter_from(b"session/") {
            let (key, value) = row?;
            if !key.starts_with(b"session/") {
                break;
            }
            let mut stored: StoredSession = decode(&value)?;
            if stored.session.shared_volume.is_some() || stored.session.root_volume != volume.id {
                continue;
            }
            if !stored.invitation.session.same_identity(&stored.session) {
                return Err(Error::AccessDenied(
                    "World session identity differs from its invitation",
                ));
            }
            let preview_key = format!("invitation/{}", stored.session.id);
            let preview = get::<PendingInvitation>(&self.metadata, preview_key.as_bytes())?.filter(
                |pending| {
                    pending.seed == stored.invitation.seed
                        && pending.invitation.as_ref() == Some(&stored.invitation)
                },
            );
            stored.invitation =
                self.correct_world_invitation(stored.invitation, volume, previous, canonical)?;
            tx.put(&key, &encode(&stored)?)?;
            if let Some(mut preview) = preview {
                preview.invitation = Some(stored.invitation.clone());
                tx.put(preview_key.as_bytes(), &encode(&preview)?)?;
            }
            // Without a pending registration AP already holds this immutable
            // session's original envelope, sealed with the discarded keys.
            tx.put(WorldLink::key(&stored.session.id).as_bytes(), &encode(&WorldLink::Stale)?)?;
            self.queue_account_record(
                tx,
                &crate::store::account::Record::Invitation {
                    invitation: stored.invitation,
                    app_name: stored.app_name,
                },
            )?;
        }
        self.reseal_pending_world_registrations(tx, volume, previous, canonical)
    }

    fn reseal_pending_world_registrations(
        &self,
        tx: &mut kvdb::WriteTxn<'_, RedbStorage>,
        volume: &Volume,
        previous: &Credentials,
        canonical: &Credentials,
    ) -> Result<()> {
        // The profile guard serializes registrations and acknowledgments. A
        // snapshot excludes operations minted in this transaction.
        let profile = self.metadata.begin_read()?;
        for row in profile.iter_from(b"pending/") {
            let (key, value) = row?;
            if !key.starts_with(b"pending/") {
                break;
            }
            let pending: PendingOperation = decode(&value)?;
            let PendingKind::RegisterSession { session, envelope } = pending.operation else {
                continue;
            };
            if session.shared_volume.is_some() || session.root_volume != volume.id {
                continue;
            }
            let original = self.stored_session(&session.id)?.invitation;
            if Invitation::open(&original.seed, &envelope)? != original
                || original.session != session
                || key.as_ref() != format!("pending/{}", pending.id).as_bytes()
            {
                return Err(Error::AccessDenied(
                    "pending World registration differs from its original",
                ));
            }
            let updated = self.correct_world_invitation(original, volume, previous, canonical)?;
            let id = Id::generate()?;
            // A corrected registration is still eligible to install the new
            // envelope. Its exact AP receipt determines whether the link works.
            tx.put(WorldLink::key(&session.id).as_bytes(), &encode(&WorldLink::Pending(id))?)?;
            let replacement = PendingOperation {
                id,
                operation: PendingKind::RegisterSession { session, envelope: updated.seal()? },
            };
            tx.put(format!("pending/{id}").as_bytes(), &encode(&replacement)?)?;
            tx.put(format!("world-registration-original/{id}").as_bytes(), &envelope)?;
            tx.del(&key)?;
        }
        Ok(())
    }

    /// A pre-recovery registration can have committed with a lost reply. Only
    /// these exact originally sealed bytes can qualify the older AP receipt.
    pub(crate) fn original_world_registration(
        &self,
        pending: &PendingOperation,
    ) -> Result<Option<Vec<u8>>> {
        let snapshot = self.metadata.begin_read()?;
        let Some(bytes) = snapshot.get(format!("pending/{}", pending.id).as_bytes())? else {
            return Ok(None);
        };
        if decode::<PendingOperation>(&bytes)? != *pending {
            return Ok(None);
        }
        let Some(bytes) =
            snapshot.get(format!("world-registration-original/{}", pending.id).as_bytes())?
        else {
            return Ok(None);
        };
        if bytes.len() > crate::store::invitation::MAX_ENVELOPE_BYTES {
            return Err(Error::LimitExceeded);
        }
        Ok(Some(bytes.to_vec()))
    }
}
