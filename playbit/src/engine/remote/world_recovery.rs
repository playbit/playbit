//! Recover an independently initialized publisher World on the account worker.
use super::*;
use crate::store::WorldRecovery;

impl Remote {
    pub(in crate::engine) fn recover_catalog_worlds(
        &mut self,
        store: &LocalStore,
        catalog: &[u8],
    ) -> Result<()> {
        for world in store.recovered_worlds(catalog)? {
            self.recover_world(store, world)?;
        }
        Ok(())
    }

    pub(super) fn recover_world(&mut self, store: &LocalStore, world: WorldRecovery) -> Result<()> {
        let id = world.volume.id;
        if !self.scope.read().admits(id) {
            return Err(
                crate::store::Error::AccessDenied("World recovery outside client scope").into()
            );
        }
        // Credential recovery authenticates before agreement. Only a World
        // handoff needs the ordinary, agreement-admitted data connection.
        self.connect(store)?;
        // No provisioning, uploads, or index repairs during discovery. AP
        // authorizes the owner on each pull and confirms the full keyed root.
        let mut transport_loss = None;
        let stage = Self::receive_volume_using(
            store,
            None,
            id,
            || store.prepare_world_recovery(&world.volume, &world.credentials, &world.scope),
            |database, target, request| {
                let pulled =
                    self.pull_received_database(store, None, id, database, target, request);
                if let Err(error) = &pulled
                    && (error
                        .downcast_ref::<ClientError>()
                        .is_some_and(ClientError::is_transport_lost)
                        || matches!(error.downcast_ref(), Some(crate::store::Error::System(_))))
                {
                    // The store's database callbacks return textual transfer errors.
                    // Retain the confirmed QUIC close for this failed pull.
                    transport_loss = self
                        .connection
                        .as_ref()
                        .and_then(|connection| connection.close_reason())
                        .map(ClientError::Connection)
                        .filter(ClientError::is_transport_lost);
                }
                pulled
            },
            |_, _| Ok(false),
        )
        .map_err(|error| transport_loss.map_or(error, Into::into))?;
        let result = store.adopt_world_recovery(
            &world.volume,
            &world.credentials,
            &world.scope,
            stage,
            || !self.canceled(),
        );
        // A background reader may still pin the provisional files. Its release
        // does not produce an account delta. Retry this unfinished installation
        // through authenticated bootstrap after the reader releases its handle.
        if matches!(result, Err(crate::store::Error::LocalContention(_))) {
            self.initializations
                .schedule_retry(initialization::Source::AccountWorld, Instant::now())?;
        }
        Ok(result?)
    }
}
