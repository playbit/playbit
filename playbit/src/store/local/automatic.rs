//! World and supported Shared bindings use ordinary AP replication; other app scopes stay local.
use super::*;
use crate::package::{AppIdentity, AutomaticVolumeRole as Role};

const ROLES: [Role; 6] =
    [Role::Root, Role::Session, Role::User, Role::UserSession, Role::Local, Role::LocalSession];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub enum AutomaticVolumeState {
    Lazy,
    Ready,
    Unavailable,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub struct AutomaticVolumeSlot {
    pub role: Role,
    pub volume: Id,
    pub overridden: bool,
    pub state: AutomaticVolumeState,
}
/// Exact local scope addresses, without opening or probing their backing files.
#[derive(Clone, Copy)]
pub(crate) struct AutomaticVolumeAddress {
    pub role: Role,
    pub volume: Id,
    pub overridden: bool,
}
/// Invited roots retain their original grant. Only canonical World invitations
/// add a device-private session address. Keep these lists inline on the data path.
pub(crate) enum GuestScopes {
    Bound([AutomaticVolumeAddress; ROLES.len()]),
    Invited(Option<AutomaticVolumeAddress>),
}
impl GuestScopes {
    pub(crate) fn address(&self, volume: Id) -> Option<&AutomaticVolumeAddress> {
        self.addresses().iter().find(|address| address.volume == volume)
    }
    pub(crate) fn addresses(&self) -> &[AutomaticVolumeAddress] {
        match self {
            Self::Bound(all) => all,
            Self::Invited(local_session) => local_session.as_slice(),
        }
    }
}
impl AutomaticVolumeAddress {
    fn resolve(role: Role, derived: Id, root: Option<Id>, user: Option<Id>) -> Self {
        let selected = match role {
            Role::Root => root,
            Role::User => user,
            _ => None,
        };
        let volume = selected.unwrap_or(derived);
        Self {
            role,
            volume,
            overridden: volume != derived || (role == Role::User && user.is_some()),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCreation {
    pub app: AppIdentity,
    pub selector: BuildSelector,
    pub resolved_build_id: String,
    pub root_volume: Id,
    /// Native callers opt in for an explicit Session declaration, including an
    /// empty one, only when no explicit Root was selected.
    #[serde(skip)]
    pub sync_shared: bool,
    pub user_volume: Option<Id>,
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct LocalSession {
    pub session: Session,
    pub seed: Seed,
    pub creation_build: String,
    pub user_volume: Option<Id>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AutomaticBinding {
    pub app: AppIdentity,
    pub role: Role,
    pub session: Option<String>,
    pub build: String,
}
fn binding_key(volume: Id) -> String {
    format!("automatic-volume/{volume}")
}

impl ImportedApp {
    fn from_package(package: &crate::package::Package) -> Result<Self> {
        Ok(Self {
            app: package
                .identity()
                .map_err(|_| Error::AccessDenied("unsigned app import"))?
                .clone(),
            build_id: package.id().map_err(|e| Error::System(e.to_string()))?,
            name: package.name().into(),
        })
    }

    fn key(&self) -> String {
        format!("imported-app/{}/{}", self.app.publisher, self.app.app_id)
    }
}

impl LocalStore {
    pub fn is_local_session(&self, id: &str) -> Result<bool> {
        Ok(self.local_session(id)?.is_some())
    }
    pub fn has_automatic_scopes(&self, id: &str) -> Result<bool> {
        Ok(self.session_scopes(id)?.is_some() || self.session(id)?.shared_volume.is_some())
    }
    pub(super) fn session_scopes(&self, id: &str) -> Result<Option<AppScope>> {
        if let Some(local) = self.local_session(id)? {
            return Ok(Some(AppScope::Session {
                id: id.into(),
                creation_build: local.creation_build,
                user_volume: local.user_volume,
            }));
        }
        let scope = get(&self.metadata, format!("automatic-session/{id}").as_bytes())?;
        match &scope {
            None => {}
            Some(AppScope::Session { id: stored, .. }) if stored == id => {}
            _ => return Err(Error::corrupt("automatic session scope identity differs")),
        }
        Ok(scope)
    }
    /// The existing invitation receipt is published atomically with Shared's
    /// first backing. Reading it never initializes data or contacts AP.
    pub(crate) fn shared_session_initialized(&self, id: &str) -> Result<bool> {
        if self.is_incognito()
            && let Some(shared) =
                self.local_session(id)?.and_then(|binding| binding.session.shared_volume)
        {
            return Ok(self.metadata.begin_read()?.has(format!("volume/{shared}").as_bytes())?);
        }
        Ok(self.metadata.begin_read()?.has(format!("session/{id}").as_bytes())?)
    }
    pub(super) fn has_implicit_local_root(&self, session: &Session) -> Result<bool> {
        Ok(self.has_automatic_scopes(&session.id)?
            && session.root_volume
                == session
                    .app
                    .volume_id(Role::Root, None, None, None)
                    .map_err(Error::InvalidInput)?)
    }
    pub(super) fn local_session(&self, id: &str) -> Result<Option<LocalSession>> {
        validate_version(id)?;
        let value: Option<LocalSession> =
            get(&self.metadata, format!("local-session/{id}").as_bytes())?;
        if let Some(value) = &value {
            let seed_matches = match &self.incognito_directory {
                Some(run) => run.session_id_matches(id, &value.seed)?,
                None => crate::store::session_id(&value.seed)? == id,
            };
            if value.session.id != id || !seed_matches {
                return Err(Error::corrupt("local session identity differs"));
            }
            validate_version(&value.creation_build)?;
            validate_version(&value.session.resolved_build_id)?;
            value.session.app.validate().map_err(Error::InvalidInput)?;
            if value.session.creator != self.account.id {
                return Err(Error::AccessDenied("local session belongs to another account"));
            }
        }
        Ok(value)
    }
    pub fn session_reference(&self, id: &str) -> Result<crate::store::SessionReference> {
        self.require_account_authority()?;
        let seed = match self.session_seed(id) {
            Ok(seed) => seed,
            Err(Error::NotFound(_)) => {
                // A displayed invitation has a code before consent admits its
                // session. Keep this fallback out of session authority/proofs.
                let pending = self.pending_invitation(id)?;
                if crate::store::session_id(&pending.seed)? != id {
                    return Err(Error::corrupt("pending invitation identity differs"));
                }
                pending.seed
            }
            Err(error) => return Err(error),
        };
        crate::store::SessionReference::new(seed)
    }
    pub fn session_references(&self) -> Result<BTreeMap<String, String>> {
        self.retained_sessions()?
            .into_iter()
            .map(|session| {
                Ok((
                    session.id.clone(),
                    crate::store::session_code(&self.session_seed(&session.id)?),
                ))
            })
            .collect()
    }
    pub fn create_session_binding(&self, request: SessionCreation) -> Result<Session> {
        self.bind_automatic_session(request, None, None)
    }
    /// A native launch retains its code before creation so an interrupted launch
    /// can resume the same binding without allocating another session.
    pub(crate) fn bind_automatic_session(
        &self,
        request: SessionCreation,
        seed: Option<Seed>,
        package: Option<&crate::package::Package>,
    ) -> Result<Session> {
        self.validate_session_creation(&request)?;
        let imported = package.map(ImportedApp::from_package).transpose()?;
        if imported
            .as_ref()
            .is_some_and(|app| app.app != request.app || app.build_id != request.resolved_build_id)
        {
            return Err(Error::InvalidInput("imported app differs from session selection"));
        }
        let seed = match seed {
            Some(seed) => seed,
            None => random_array::<SEED_BYTES>()?,
        };
        let id = SessionKeys::derive(&seed)?.session_id();
        let shared_volume = request
            .sync_shared
            .then(|| self.automatic_volume_id(&request.app, Some(&id), Role::Session))
            .transpose()?;
        let session = Session {
            id,
            app: request.app,
            update_authority: match request.selector {
                BuildSelector::App { .. } => UpdateAuthority::App,
                BuildSelector::Exact { .. } => UpdateAuthority::Creator,
            },
            selector: request.selector,
            resolved_build_id: request.resolved_build_id.clone(),
            root_volume: request.root_volume,
            shared_volume,
            creator: self.account.id,
        };
        self.retain_session_binding(
            LocalSession {
                session,
                seed,
                creation_build: request.resolved_build_id,
                user_volume: request.user_volume,
            },
            imported.as_ref(),
        )
    }

    fn retain_session_binding(
        &self,
        retained: LocalSession,
        imported: Option<&ImportedApp>,
    ) -> Result<Session> {
        let session = &retained.session;
        let _profile = self.lock_profile()?;
        // An explicit override can name another app's private Local volume.
        // Keep its final binding and the removal inventory serialized.
        let snapshot = self.metadata.begin_read()?;
        for volume in Some(session.root_volume).into_iter().chain(retained.user_volume) {
            if snapshot.has(app_removal::erased_local_volume(volume).as_bytes())? {
                return Err(Error::NotFound("selected local volume was erased"));
            }
        }
        drop(snapshot);
        if let Some(previous) = self.local_session(&session.id)? {
            let mut original = session.clone();
            original.shared_volume = previous.session.shared_volume;
            if previous.session == original
                && previous.creation_build == retained.creation_build
                && previous.user_volume == retained.user_volume
            {
                return Ok(previous.session);
            }
            return Err(Error::InvalidInput("session creation code already has another binding"));
        }
        if self.metadata.begin_read()?.has(format!("session/{}", session.id).as_bytes())? {
            if self.session(&session.id)? == *session
                && self.session_scopes(&session.id)?
                    == Some(AppScope::Session {
                        id: session.id.clone(),
                        creation_build: retained.creation_build,
                        user_volume: retained.user_volume,
                    })
            {
                return Ok(retained.session);
            }
            return Err(Error::InvalidInput(
                "session creation code belongs to an ordinary session",
            ));
        }
        profile_format::enable_local_app_scopes(self)?;
        if session.shared_volume.is_some() {
            profile_format::enable_shared_sessions(self)?;
        }
        let started = now_unix_secs();
        let mut tx = self.metadata.begin_write(started)?;
        tx.put(format!("session-start/{}", session.id).as_bytes(), &started.to_le_bytes())?;
        tx.put(format!("local-session/{}", session.id).as_bytes(), &encode(&retained)?)?;
        let changed = match imported {
            Some(imported) => self.stage_app_import(&mut tx, imported)?,
            None => false,
        };
        tx.commit()?;
        self.committed_account_record(changed);
        drop(_profile);
        self.publish_automatic_session(&session.id)?;
        Ok(retained.session)
    }
    fn validate_session_creation(&self, request: &SessionCreation) -> Result<()> {
        self.require_account_authority()?;
        request.app.validate().map_err(Error::InvalidInput)?;
        validate_version(&request.resolved_build_id)?;
        match &request.selector {
            BuildSelector::Exact { build_id } if build_id == &request.resolved_build_id => {}
            BuildSelector::App { app } if app == &request.app => {}
            _ => return Err(Error::InvalidInput("session app/build selection differs")),
        }
        let default_root =
            request.app.volume_id(Role::Root, None, None, None).map_err(Error::InvalidInput)?;
        if request.sync_shared && request.root_volume != default_root {
            return Err(Error::InvalidInput(
                "Shared synchronization requires the default World binding",
            ));
        }
        for volume in
            [Some(request.root_volume).filter(|id| *id != default_root), request.user_volume]
                .into_iter()
                .flatten()
        {
            self.authorize(
                &Access::owner(self.account.id),
                &self.index(volume)?,
                Permission::Read,
            )?;
        }
        Ok(())
    }

    /// Publishing preserves the seed and scope identities selected by the offline launch.
    pub(crate) fn publish_automatic_session(&self, id: &str) -> Result<()> {
        if self.is_incognito() {
            return Ok(());
        }
        let Some(local) = self.local_session(id)? else { return Ok(()) };
        // Shared is the immutable session capability. World publication must
        // neither replace it nor discard the creator's initializer authority.
        if local.session.shared_volume.is_some() {
            return Ok(());
        }
        let volume = match self.volume(local.session.root_volume) {
            Ok(volume) => volume,
            Err(Error::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        if !volume.share_key_with_service || !self.replication_supported(volume.id)? {
            return Ok(());
        }
        let operations = self.session_dependency_operations(&local.session)?;
        let _guards = operations.lock()?;
        let Some(local) = self.local_session(id)? else { return Ok(()) };
        // Account recovery has the descriptor before the policy. Keep the local
        // session until ordinary synchronization can publish its existing World.
        if !self.has_volume_index(volume.id)? {
            return Ok(());
        }
        let mut index = self.index(volume.id)?;
        if volume.owner == self.account.id
            && index.provisioned_versions.insert(local.session.resolved_build_id.clone())
        {
            self.save_index(&index)?;
        }
        index.admit(self.account.id, &local.session, volume.id)?;
        self.commit_automatic_session(id, local, volume)
    }

    fn commit_automatic_session(
        &self,
        id: &str,
        local: LocalSession,
        volume: Volume,
    ) -> Result<()> {
        let _profile = self.lock_profile()?;
        profile_format::enable_hosted_app_scopes(self)?;
        let scope = AppScope::Session {
            id: id.into(),
            creation_build: local.creation_build,
            user_volume: local.user_volume,
        };
        let invitation = Invitation {
            seed: local.seed,
            session: local.session.clone(),
            root: Some(volume),
            root_credentials: Some(self.credentials(local.session.root_volume)?),
            shared: None,
        };
        let pending = PendingOperation {
            id: Id::generate()?,
            operation: PendingKind::RegisterSession {
                session: local.session.clone(),
                envelope: invitation.seal()?,
            },
        };
        let stored = StoredSession {
            app_name: self.cached_app_name(&local.session.resolved_build_id)?,
            session: local.session,
            invitation,
        };
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        tx.put(format!("session/{id}").as_bytes(), &encode(&stored)?)?;
        self.write_app_scope(&mut tx, &scope)?;
        tx.put(format!("pending/{}", pending.id).as_bytes(), &encode(&pending)?)?;
        tx.del(format!("local-session/{id}").as_bytes())?;
        self.queue_account_record(
            &mut tx,
            &crate::store::account::Record::Invitation {
                invitation: stored.invitation,
                app_name: stored.app_name,
            },
        )?;

        let grants = tx
            .get(format!("session-mounts/{id}").as_bytes())?
            .map(|bytes| decode(&bytes))
            .transpose()?;
        if let Some(grants) = grants {
            self.queue_account_record(
                &mut tx,
                &crate::store::account::Record::PersonalVolumes { session: id.into(), grants },
            )?;
        }

        tx.commit()?;
        self.changes.account_changed();
        Ok(())
    }

    pub(super) fn validate_app_scope(&self, scope: &AppScope) -> Result<()> {
        scope.validate()?;
        if let AppScope::World { app, .. } = scope
            && app.publisher != self.account.id
        {
            return Err(Error::AccessDenied("World binding belongs to another publisher"));
        }
        match scope {
            AppScope::World { app, build, initialization } => {
                let volume = self.automatic_volume_id(app, None, Role::Root)?;
                if let Some(binding) = self.automatic_binding(volume)? {
                    let receipt: Option<[u8; 32]> =
                        get(&self.metadata, initialization::receipt_key(volume).as_bytes())?;
                    let descriptor: Volume = required(&self.metadata, format!("volume/{volume}"))?;
                    if binding.app != *app
                        || binding.role != Role::Root
                        || binding.session.is_some()
                        || binding.build != *build
                        || receipt.as_ref() != Some(initialization)
                        || !descriptor.share_key_with_service
                    {
                        return Err(Error::AccessDenied("original World binding differs"));
                    }
                }
            }
            AppScope::Session { id, creation_build, user_volume } => {
                if let Some(local) = self.local_session(id)?
                    && (local.creation_build != *creation_build
                        || local.user_volume != *user_volume)
                {
                    return Err(Error::AccessDenied("original session scopes differ"));
                }
            }
        }
        let previous: Option<AppScope> = get(&self.metadata, scope.logical_key()?.as_bytes())?;
        if previous.as_ref().is_some_and(|previous| previous != scope) {
            return Err(Error::AccessDenied("automatic scope binding differs"));
        }
        Ok(())
    }

    pub(super) fn write_app_scope(
        &self,
        tx: &mut kvdb::WriteTxn<'_, RedbStorage>,
        scope: &AppScope,
    ) -> Result<()> {
        self.validate_app_scope(scope)?;
        tx.put(scope.logical_key()?.as_bytes(), &encode(scope)?)?;
        if let AppScope::World { app, build, initialization } = scope {
            let volume =
                app.volume_id(Role::Root, None, None, None).map_err(Error::InvalidInput)?;
            write_binding(
                tx,
                volume,
                &AutomaticBinding {
                    app: app.clone(),
                    role: Role::Root,
                    session: None,
                    build: build.clone(),
                },
            )?;
            tx.put(initialization::receipt_key(volume).as_bytes(), &encode(initialization)?)?;
        }
        Ok(())
    }

    pub(super) fn hosted_app_scopes(&self) -> Result<Vec<AppScope>> {
        let mut scopes = scan(&self.metadata, "automatic-world/")?;
        scopes.extend(scan::<AppScope>(&self.metadata, "automatic-session/")?);
        Ok(scopes)
    }
    pub fn select_development_build(&self, previous: &Session, build: &str) -> Result<()> {
        validate_version(build)?;
        let gate = self.session_operation(&previous.id)?;
        let _guard = gate.lock()?;
        let _profile = self.lock_profile()?;
        if let Some(mut retained) = self.local_session(&previous.id)? {
            if retained.session != *previous || previous.creator != self.account.id {
                return Err(Error::AccessDenied("session changed before code update"));
            }
            retained.session.resolved_build_id = build.into();
            retained.session.selector = BuildSelector::Exact { build_id: build.into() };
            retained.session.update_authority = UpdateAuthority::Creator;
            if retained.session == *previous {
                return Ok(());
            }
            put(&self.metadata, format!("local-session/{}", previous.id).as_bytes(), &retained)?;
            self.changes.local_policy_changed();
            return Ok(());
        }
        drop(_profile);
        drop(_guard);
        let mut updated = previous.clone();
        updated.resolved_build_id = build.into();
        updated.selector = BuildSelector::Exact { build_id: build.into() };
        self.adopt_session(previous, &updated)
    }
    pub fn remember_imported_app(&self, package: &crate::package::Package) -> Result<()> {
        let imported = ImportedApp::from_package(package)?;
        let _profile = self.lock_profile()?;
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        let changed = self.stage_app_import(&mut tx, &imported)?;
        tx.commit()?;
        self.committed_account_record(changed);
        Ok(())
    }

    // Package updates refresh the selected build for apps previously imported
    // here. Watching source and publishing a build never change list membership.
    #[cfg(feature = "app-host")]
    pub(crate) fn refresh_imported_app(&self, package: &crate::package::Package) -> Result<()> {
        let imported = ImportedApp::from_package(package)?;
        let _profile = self.lock_profile()?;
        let key = imported.key();
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        if tx.has(key.as_bytes())? {
            tx.put(key.as_bytes(), &encode(&imported)?)?;
            tx.commit()?;
        }
        Ok(())
    }

    fn stage_app_import(
        &self,
        tx: &mut kvdb::WriteTxn<'_, RedbStorage>,
        imported: &ImportedApp,
    ) -> Result<bool> {
        let key = imported.key();
        if !tx.has(key.as_bytes())? {
            // Retain hidden package metadata while there is space, so an
            // explicit rejoin can reuse it. Removed apps don't consume slots
            // that a new import needs.
            let mut count = 0;
            let mut reclaim = None;
            for entry in tx.iter_from(b"imported-app/") {
                let (key, value) = entry?;
                if !key.starts_with(b"imported-app/") {
                    break;
                }
                count += 1;
                if count > 256 {
                    return Err(Error::LimitExceeded);
                }
                if reclaim.is_none() {
                    let previous: ImportedApp = decode(&value)?;
                    if tx.has(self.removed_app_key(&previous.app).as_bytes())? {
                        reclaim = Some(key.to_vec());
                    }
                }
            }
            if count == 256 {
                tx.del(&reclaim.ok_or(Error::LimitExceeded)?)?;
            }
        }
        tx.put(key.as_bytes(), &encode(imported)?)?;
        self.stage_app_removed(tx, &imported.app, false)
    }
    pub fn imported_apps(&self) -> Result<Vec<ImportedApp>> {
        let tx = self.metadata.begin_read()?;
        let mut apps = Vec::new();
        for (index, entry) in tx.iter_from(b"imported-app/").enumerate() {
            let (key, value) = entry?;
            if !key.starts_with(b"imported-app/") {
                break;
            }
            if index >= 256 {
                return Err(Error::LimitExceeded);
            }
            let app: ImportedApp = decode(&value)?;
            if !tx.has(self.removed_app_key(&app.app).as_bytes())? {
                apps.push(app);
            }
        }
        Ok(apps)
    }
    pub fn automatic_volume_id(
        &self,
        app: &AppIdentity,
        session: Option<&str>,
        role: Role,
    ) -> Result<Id> {
        let session = if role.is_session() {
            Some(
                crate::identifier::decode(
                    session.ok_or(Error::InvalidInput("scope requires a session"))?,
                )
                .map_err(|_| Error::InvalidInput("invalid scope session"))?,
            )
        } else {
            None
        };
        app.volume_id(
            role,
            session,
            role.has_account().then_some(self.account.id),
            role.is_local().then_some(self.installation()),
        )
        .map_err(Error::InvalidInput)
    }
    pub fn app_volumes(&self, app: &AppIdentity) -> Result<Vec<AutomaticVolumeSlot>> {
        app.validate().map_err(Error::InvalidInput)?;
        let key = format!("imported-app/{}/{}", app.publisher, app.app_id);
        let imported = self.metadata.begin_read()?.has(key.as_bytes())?;
        [Role::Root, Role::User, Role::Local]
            .into_iter()
            .map(|role| {
                let mut slot = self.automatic_slot(app, None, role)?;
                // Session-only catalog entries have no app-level initializer yet.
                if slot.state == AutomaticVolumeState::Lazy && !imported {
                    slot.state = AutomaticVolumeState::Unavailable;
                }
                Ok(slot)
            })
            .collect()
    }
    pub fn automatic_volumes(&self, id: &str) -> Result<Vec<AutomaticVolumeSlot>> {
        let session = self.session(id)?;
        ROLES
            .into_iter()
            .map(|role| self.automatic_slot(&session.app, Some(&session), role))
            .collect()
    }
    pub(super) fn admits_automatic_data(
        &self,
        access: &Access,
        session: &Session,
        volume: Id,
    ) -> Result<bool> {
        let scopes = self.guest_scopes(session)?;
        if scopes.address(volume).is_none() {
            return Ok(false);
        }
        match scopes {
            GuestScopes::Bound(_) => Ok(true),
            // A derived address can be listed before first use. Data access also
            // requires the private binding committed with the recipient's backing.
            GuestScopes::Invited(_) => Ok(access.account == self.account.id
                && self.automatic_binding(volume)?.is_some_and(|binding| {
                    binding.role == Role::LocalSession
                        && binding.app == session.app
                        && binding.session.as_deref() == Some(session.id.as_str())
                })),
        }
    }
    pub(crate) fn guest_scopes(&self, session: &Session) -> Result<GuestScopes> {
        if !self.session(&session.id)?.same_identity(session) {
            return Err(Error::AccessDenied("local session binding changed"));
        }
        let user_volume = match self.session_scopes(&session.id)? {
            Some(AppScope::Session { user_volume, .. }) => user_volume,
            _ if session.shared_volume.is_some() => None,
            _ => {
                // An invited World retains ordinary Root admission. Its one
                // private guest scope derives from this account and installation.
                let world = self.automatic_volume_id(&session.app, None, Role::Root)?;
                if session.root_volume != world {
                    return Ok(GuestScopes::Invited(None));
                }
                let role = Role::LocalSession;
                let volume = self.automatic_volume_id(&session.app, Some(&session.id), role)?;
                return Ok(GuestScopes::Invited(Some(AutomaticVolumeAddress {
                    role,
                    volume,
                    overridden: false,
                })));
            }
        };
        self.resolve_automatic_volume_addresses(
            &session.app,
            &session.id,
            session.root_volume,
            user_volume,
        )
        .map(GuestScopes::Bound)
    }
    pub(super) fn resolve_automatic_volume_addresses(
        &self,
        app: &AppIdentity,
        session: &str,
        root_volume: Id,
        user_volume: Option<Id>,
    ) -> Result<[AutomaticVolumeAddress; 6]> {
        let mut addresses = ROLES.map(|role| AutomaticVolumeAddress {
            role,
            volume: root_volume,
            overridden: false,
        });
        for address in &mut addresses {
            let role = address.role;
            let derived = self.automatic_volume_id(app, Some(session), role)?;
            *address =
                AutomaticVolumeAddress::resolve(role, derived, Some(root_volume), user_volume);
        }
        Ok(addresses)
    }
    fn automatic_slot(
        &self,
        app: &AppIdentity,
        retained: Option<&Session>,
        role: Role,
    ) -> Result<AutomaticVolumeSlot> {
        let session = retained.map(|session| session.id.as_str());
        let derived = self.automatic_volume_id(app, session, role)?;
        let user_override = if role == Role::User {
            session.map(|id| self.session_scopes(id)).transpose()?.flatten().and_then(|s| match s {
                AppScope::Session { user_volume, .. } => user_volume,
                _ => None,
            })
        } else {
            None
        };
        let address = AutomaticVolumeAddress::resolve(
            role,
            derived,
            retained.map(|s| s.root_volume),
            user_override,
        );
        self.automatic_slot_at(app, retained, address)
    }
    pub(crate) fn automatic_slot_at(
        &self,
        app: &AppIdentity,
        retained: Option<&Session>,
        address: AutomaticVolumeAddress,
    ) -> Result<AutomaticVolumeSlot> {
        let AutomaticVolumeAddress { volume, role, overridden } = address;
        let session = retained.map(|session| session.id.as_str());
        let shared =
            role == Role::Session && retained.is_some_and(|s| s.shared_volume == Some(volume));
        let invited_world = role == Role::Root && !overridden && app.publisher != self.account.id;
        let creator = session.map(|id| self.local_session(id)).transpose()?.flatten().is_some();
        let state = match self.volume(volume) {
            Ok(_)
                if (shared
                    || overridden
                    || invited_world
                    || self.is_automatic_volume(volume)?)
                    && self
                        .path
                        .join(crate::paths::VOLUMES)
                        .join(volume.to_string())
                        .join(crate::store::DatabaseId::Index.file_name())
                        .try_exists()
                        .map_err(io)?
                    && self.has_volume_index(volume)? =>
            {
                if invited_world && !self.invited_world_slot_ready(app, session, volume)? {
                    AutomaticVolumeState::Unavailable
                } else {
                    AutomaticVolumeState::Ready
                }
            }
            Ok(_) => AutomaticVolumeState::Unavailable,
            Err(Error::NotFound(_))
                if (shared && !creator)
                    || (overridden
                        && volume != self.automatic_volume_id(app, session, role)?)
                    || (role == Role::Root && app.publisher != self.account.id)
                    || (role == Role::Session
                        && retained.is_some_and(|s| s.creator != self.account.id)) =>
            {
                AutomaticVolumeState::Unavailable
            }
            Err(Error::NotFound(_)) => AutomaticVolumeState::Lazy,
            Err(error) => return Err(error),
        };
        Ok(AutomaticVolumeSlot { role, volume, state, overridden })
    }
    fn invited_world_slot_ready(
        &self,
        app: &AppIdentity,
        session: Option<&str>,
        volume: Id,
    ) -> Result<bool> {
        if let Some(id) = session {
            return self.invited_world_ready(id, volume);
        }
        // App data spans rooms. One admitted, retained room can supply its
        // publisher's World even if another room has lost access.
        for room in self.retained_sessions()? {
            if room.app == *app
                && room.root_volume == volume
                && self.invited_world_ready(&room.id, volume)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub(crate) fn invited_world_ready(&self, id: &str, volume: Id) -> Result<bool> {
        let session = self.session(id)?;
        if !self.has_volume_index(volume)? || self.session_denial(id)?.is_some() {
            return Ok(false);
        }
        let access = Access::session_version(self.account.id, id, &session.resolved_build_id);
        let admitted = self
            .check_authority(&access, volume, None)
            .and_then(|()| self.check_participant(volume, self.account.id))
            .and_then(|()| self.check_world_admission(&session))
            .and_then(|()| {
                let source_root = self.is_incognito()
                    && self.check_incognito_binding(&access, &session, Some(volume))?;
                self.admit_local_world(&self.index(volume)?, self.account.id, &session, source_root)
            });
        match admitted {
            Ok(()) => Ok(true),
            Err(Error::AccessDenied(_) | Error::ParticipantRevoked { .. }) => Ok(false),
            Err(Error::NotFound(_)) if self.is_incognito() => Ok(false),
            Err(error) => Err(error),
        }
    }
    pub(super) fn admit_local_world(
        &self,
        policy: &MetadataPolicy,
        account: Id,
        session: &Session,
        source_root: bool,
    ) -> Result<()> {
        if source_root {
            // The source checked provisioning. The private World still checks
            // its captured binding and ACL before exposing its own data.
            policy.validate_world_binding(session)?;
            return policy.authorize(account, Permission::Read);
        }
        policy.admit_world(account, session)
    }
    pub(super) fn automatic_binding(&self, id: Id) -> Result<Option<AutomaticBinding>> {
        get(&self.metadata, binding_key(id).as_bytes())
    }
    #[cfg(feature = "connected-engine")]
    pub(crate) fn is_publisher_world(&self, id: Id) -> Result<bool> {
        Ok(self.automatic_binding(id)?.is_some_and(|binding| {
            binding.role == Role::Root && binding.app.publisher == self.account.id
        }))
    }
    /// A newly sealed root-backed session can expose the World's keys to other
    /// devices. Qualify the immutable registration bytes under this account
    /// and the current local volume before asking AP to confirm provisioning.
    #[cfg(feature = "connected-engine")]
    pub(crate) fn world_invitation_provision(
        &self,
        session: &Session,
        envelope: &[u8],
    ) -> Result<Option<ServiceProvisioning>> {
        if session.shared_volume.is_some() {
            return Ok(None);
        }
        let _authority = self.lock_account_authority()?;
        let volume = session.root_volume;
        let operations = self.operations(&[volume])?;
        let _guards = operations.lock()?;
        if !self.is_publisher_world(volume)? {
            return Ok(None);
        }
        let stored = self.stored_session(&session.id)?;
        let invitation = Invitation::open(&stored.invitation.seed, envelope)?;
        let local = self.index(volume)?.volume;
        let credentials = self.credentials(volume)?;
        if !local.same_identity(&self.volume(volume)?)
            || !local.share_key_with_service
            || local.owner != self.account.id
            || !stored.session.same_identity(session)
            || &invitation.session != session
            || !local.same_identity(invitation.replica_volume()?)
            || invitation.replica_credentials()? != &credentials
        {
            return Err(Error::AccessDenied("World invitation differs from its publisher volume"));
        }
        Ok(Some(ServiceProvisioning { volume: local, database_key: credentials.database_key }))
    }
    pub fn is_automatic_volume(&self, id: Id) -> Result<bool> {
        Ok(self.automatic_binding(id)?.is_some())
    }
    #[cfg(feature = "app-host")]
    pub(crate) fn automatic_volume_ids(
        &self,
        volumes: &[Volume],
        sessions: &[Session],
    ) -> Result<Vec<Id>> {
        // An invited World retains the publisher's ownership and has no local
        // initializer binding. A session's explicit Root stays an ordinary volume.
        let mut worlds = BTreeSet::new();
        for session in sessions {
            if session.app.publisher != self.account.id
                && session.root_volume
                    == self.automatic_volume_id(&session.app, None, Role::Root)?
            {
                worlds.insert((session.root_volume, session.app.publisher));
            }
        }
        let snapshot = self.metadata.begin_read()?;
        let mut ids = Vec::new();
        for volume in volumes {
            if (!volume.personal
                && volume.share_key_with_service
                && worlds.contains(&(volume.id, volume.owner)))
                || snapshot.has(binding_key(volume.id).as_bytes())?
            {
                ids.push(volume.id);
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }
    pub fn require_replication_supported(&self, id: Id) -> Result<()> {
        if !self.replication_supported(id)? {
            return Err(Error::Unsupported("encrypted private app scope synchronization"));
        }
        Ok(())
    }
    pub fn replication_supported(&self, id: Id) -> Result<bool> {
        if self.is_incognito() {
            return Ok(false);
        }
        Ok(match self.automatic_binding(id)? {
            Some(binding) => match binding.role {
                Role::Root => {
                    required::<Volume>(&self.metadata, format!("volume/{id}"))?
                        .share_key_with_service
                }
                Role::Session => {
                    let session =
                        binding.session.ok_or(Error::corrupt("Shared binding has no session"))?;
                    let retained = match self.local_session(&session)? {
                        Some(local) => local.session,
                        None => {
                            required::<StoredSession>(&self.metadata, format!("session/{session}"))?
                                .session
                        }
                    };
                    retained.shared_volume == Some(id)
                }
                _ => false,
            },
            None => true,
        })
    }

    pub(super) fn publish_shared_session(
        &self,
        tx: &mut kvdb::WriteTxn<'_, RedbStorage>,
        binding: &AutomaticBinding,
        volume: &Volume,
        credentials: &Credentials,
    ) -> Result<bool> {
        if binding.role != Role::Session {
            return Ok(false);
        }
        let id = binding.session.as_ref().ok_or(Error::corrupt("Shared binding has no session"))?;
        // Hosted World sessions retain local Session scopes without publishing
        // another invitation or requiring their retired local-session record.
        if self.session(id)?.shared_volume != Some(volume.id) {
            return Ok(false);
        }
        let local = self
            .local_session(id)?
            .ok_or(Error::AccessDenied("only the creator initializes Shared"))?;
        let invitation = Invitation {
            seed: local.seed,
            session: local.session.clone(),
            root: None,
            root_credentials: None,
            shared: Some(crate::store::SharedVolume {
                volume: volume.clone(),
                credentials: credentials.clone(),
            }),
        };
        invitation.verify()?;
        let envelope = invitation.seal()?;
        let pending = PendingOperation {
            id: Id::generate()?,
            operation: PendingKind::RegisterSession { session: local.session.clone(), envelope },
        };
        let app_name = self.cached_app_name(&local.session.resolved_build_id)?;
        tx.put(
            format!("session/{id}").as_bytes(),
            &encode(&StoredSession {
                app_name: app_name.clone(),
                session: local.session,
                invitation: invitation.clone(),
            })?,
        )?;
        tx.put(format!("pending/{}", pending.id).as_bytes(), &encode(&pending)?)?;
        self.write_app_scope(
            tx,
            &AppScope::Session {
                id: id.clone(),
                creation_build: local.creation_build,
                user_volume: local.user_volume,
            },
        )?;
        self.queue_account_record(
            tx,
            &crate::store::account::Record::Invitation { invitation, app_name },
        )
    }
    pub fn open_app_volume(&self, app: &AppIdentity, role: Role) -> Result<Volume> {
        if role.is_session() {
            return Err(Error::InvalidInput("app scope requires an app role"));
        }
        if role == Role::Root && app.publisher != self.account.id {
            let slot = self.automatic_slot(app, None, role)?;
            if slot.state != AutomaticVolumeState::Ready {
                return Err(Error::AccessDenied(
                    "this app scope's data is unavailable on this device",
                ));
            }
            return self.volume(slot.volume);
        }
        let imported = self
            .imported_apps()?
            .into_iter()
            .find(|i| &i.app == app)
            .ok_or(Error::NotFound("imported app"))?;
        self.open_automatic_slot(app, None, role, &imported.build_id)
    }
    pub fn open_automatic_volume(&self, id: &str, role: Role) -> Result<Volume> {
        self.require_account_authority()?;
        if self.session_denial(id)?.is_some() {
            return Err(Error::AccessDenied("session participant revoked"));
        }
        let session = self.session(id)?;
        let build = if role.is_session() {
            self.session_scopes(id)?
                .and_then(|s| match s {
                    AppScope::Session { creation_build, .. } => Some(creation_build),
                    _ => None,
                })
                .unwrap_or_else(|| session.resolved_build_id.clone())
        } else {
            session.resolved_build_id.clone()
        };
        let volume = self.open_automatic_slot(&session.app, Some(&session), role, &build)?;
        if role == Role::Root {
            self.publish_automatic_session(id)?;
        }
        Ok(volume)
    }
    fn open_automatic_slot(
        &self,
        app: &AppIdentity,
        retained: Option<&Session>,
        role: Role,
        build: &str,
    ) -> Result<Volume> {
        let slot = self.automatic_slot(app, retained, role)?;
        if slot.state == AutomaticVolumeState::Lazy {
            self.check_app_data_erasure(slot.volume, role)?;
        }
        if slot.state == AutomaticVolumeState::Unavailable {
            return Err(Error::AccessDenied("this app scope's data is unavailable on this device"));
        }
        let session = retained.map(|s| s.id.as_str());
        let shared =
            role == Role::Session && retained.is_some_and(|s| s.shared_volume == Some(slot.volume));
        if slot.overridden {
            return self.volume(slot.volume);
        }
        let binding = AutomaticBinding {
            app: app.clone(),
            role,
            session: role.is_session().then(|| session.expect("session role checked").into()),
            build: build.into(),
        };
        if slot.state == AutomaticVolumeState::Ready {
            if shared
                || (role == Role::Root && session.is_some() && app.publisher != self.account.id)
            {
                return self.volume(slot.volume);
            }
            let actual = self
                .automatic_binding(slot.volume)?
                .ok_or(Error::AccessDenied("automatic address belongs to an ordinary volume"))?;
            if actual.app != binding.app || actual.role != role || actual.session != binding.session
            {
                return Err(Error::AccessDenied("automatic volume binding differs"));
            }
            return self.volume(slot.volume);
        }
        if role == Role::Root && app.publisher != self.account.id {
            return Err(Error::AccessDenied("only the publisher can initialize World"));
        }
        if role == Role::Session
            && ((shared
                && self
                    .local_session(session.ok_or(Error::InvalidInput("missing session"))?)?
                    .is_none())
                || self.session(session.ok_or(Error::InvalidInput("missing session"))?)?.creator
                    != self.account.id)
        {
            return Err(Error::AccessDenied("Shared synchronization is not supported yet"));
        }
        let path = self.path.join(crate::paths::BUILDS).join(build);
        let package =
            crate::package::Package::open(&path).map_err(|e| Error::System(e.to_string()))?;
        let package = self
            .authenticate_package(package, now_unix_secs())
            .map_err(|e| Error::System(e.to_string()))?;
        if package.id().map_err(|e| Error::System(e.to_string()))? != build {
            return Err(Error::AccessDenied("scope initializer build differs"));
        }
        if package.identity().map_err(|_| Error::AccessDenied("scope requires signed code"))? != app
        {
            return Err(Error::AccessDenied("scope initializer app differs"));
        }
        let declaration = package.initializer(role).map_err(|e| Error::System(e.to_string()))?;
        self.initialize_automatic(slot.volume, &binding, &declaration)
    }
    pub fn materialize_automatic_access(&self, access: &Access, volume: Id) -> Result<()> {
        let Some(id) = &access.session_id else { return Ok(()) };
        let session = self.session(id)?;
        let scopes = self.guest_scopes(&session)?;
        // Bound sessions also check the root before an explicit mount is used.
        let address = scopes.address(volume);
        if matches!(scopes, GuestScopes::Bound(_)) || address.is_some() {
            self.admit_binding(access, session.root_volume)?;
        }
        if let Some(address) = address {
            if access.account != self.account.id {
                return Err(Error::AccessDenied("automatic volume belongs to another account"));
            }
            self.open_automatic_volume(id, address.role)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

pub(super) fn write_binding(
    tx: &mut kvdb::WriteTxn<'_, RedbStorage>,
    volume: Id,
    binding: &AutomaticBinding,
) -> Result<()> {
    tx.put(binding_key(volume).as_bytes(), &encode(binding)?)?;
    Ok(())
}
