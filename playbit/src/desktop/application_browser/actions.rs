//! Selection and exact-instance actions preserve durable bindings and launch ownership.
use super::*;

impl Shell {
    pub(in crate::desktop) fn dismiss_invitation(&mut self, cx: &mut Context<Self>) {
        let Some(mut preview) = self.invitation.take() else { return };
        self.join_dialog = None;
        self.invitation_resume = None;
        self.joining = false;
        if self.invitation_link.as_ref().is_none_or(|link| link.internal_id() == preview.session) {
            self.invitation_link = None;
            self.join_preview = None;
        }
        let saved =
            self.saved_invitations.iter_mut().find(|saved| saved.session == preview.session);
        let app = preview
            .received
            .as_ref()
            .or_else(|| saved.as_deref().and_then(|saved| saved.received.as_ref()))
            .map(|received| received.session.app.clone())
            .or_else(|| {
                self.applications
                    .catalog
                    .iter()
                    .find(|row| row.id == preview.session)
                    .map(|row| row.app.clone())
            });
        let Some(app) = app else { return };
        // The explicit preview can carry the envelope before the catalog notification arrives.
        if preview.received.is_some() {
            if let Some(saved) = saved {
                if saved.received.is_none() {
                    saved.received = preview.received;
                    self.rebuild_application_list();
                }
            } else if self.saved_invitations.len() < MAX_SESSIONS {
                preview.paused = true;
                self.saved_invitations.push(preview);
                self.rebuild_application_list();
            } else {
                self.error = "Playbit can display invitations for up to 256 sessions.".into();
                return;
            }
        }
        // Returning to the previous app must preserve a newer link already
        // admitted while this invitation was still onscreen.
        let pending_link = self.invitation_link.take();
        if self.select_application_target(Target::Application(app), cx) {
            self.sidebar_volumes = false;
        }
        self.invitation_link = pending_link;
    }

    /// Select an app this shell just registered with the engine. The engine
    /// already lists it, so a catalog read admitted now is the first to show it;
    /// reads still in flight may predate the registration.
    pub(in crate::desktop) fn select_registered_app(&mut self, app: AppIdentity) {
        // The queue reports its own admission failure. The app is registered either way
        // and appears with the next catalog read; it is only left unselected.
        if let Ok(admission) = self.send.enqueue(Request::Status) {
            self.applications.registered = Some((admission, app));
        }
    }

    pub(in crate::desktop) fn checked_registered_app(
        &mut self,
        admission: u64,
        cx: &mut Context<Self>,
    ) {
        if self.applications.registered.as_ref().is_none_or(|(check, _)| *check != admission) {
            return;
        }
        let Some((_, app)) = self.applications.registered.take() else { return };
        // The build can take minutes. Leave whatever the user opened meanwhile in place.
        if self.showing_launcher()
            && !self.modal_open(cx)
            && self.applications.apps.iter().any(|listed| listed.identity == app)
        {
            self.select_application_target(Target::Application(app), cx);
        }
    }

    pub(super) fn select_application_target(
        &mut self,
        target: Target,
        cx: &mut Context<Self>,
    ) -> bool {
        if !matches!(&target, Target::Scope { .. }) {
            self.applications.pending_scope = None;
        }
        match target {
            Target::Trash => {
                if !self.prepare_browser_navigation(cx) {
                    return false;
                }
                self.cancel_invitation_restoration();
                self.leave_invitation();
                self.selected = None;
                self.sidebar_session = None;
                self.opening = None;
                self.browser = None;
                self.new_session = None;
                self.personal = None;
                self.joining = false;
                self.error.clear();
                self.applications.clear_selection();
                self.trash_open = true;
                self.refresh_logs(cx);
            }
            Target::TrashedVolume(id) => {
                let Some(volume) = self.trashed_volumes.iter().find(|row| row.id == id).cloned()
                else {
                    return false;
                };
                let schema = self.applications.schema_for_volume(id);
                return self.select_volume_in(volume, None, schema, cx);
            }
            Target::Volume(id) => {
                let Some(volume) = self.catalog_volume(id).cloned() else {
                    return false;
                };
                return self.select_volume(volume, cx);
            }
            Target::Application(identity) => {
                if !self.prepare_browser_navigation(cx) {
                    return false;
                }
                if let Some(pending) = self
                    .applications
                    .uncertain_creations
                    .iter_mut()
                    .find(|p| p.app == identity && p.settled)
                {
                    // User reselected the app to check whether a session was created.
                    // A stale status or an unrelated rebuild cannot rearm the button.
                    match self.send.enqueue(Request::Status) {
                        Ok(admission) => pending.catalog_check = Some(admission),
                        Err(error) => {
                            self.error = format!(
                                "Playbit couldn’t refresh the session list. Select the app again. {error}"
                            );
                        }
                    }
                }
                self.applications.clear_selection();
                self.trash_open = false;
                self.applications.selected = Some(identity);
                self.applications.details.recheck_source_on_selection();
                self.sidebar_session = None;
                self.selected = None;
                self.browser = None;
                self.new_session = None;
                self.personal = None;
                self.leave_invitation();
                self.opening = None;
                self.refresh_logs(cx);
                self.applications.scope_refresh_needed = true;
                self.refresh_application_scopes(cx);
            }
            Target::Session(id) => {
                return self.select_browser_session(id, self.sidebar_volumes, cx);
            }
            Target::Invitation(id) => {
                if !self.prepare_browser_navigation(cx)
                    || self.applications.catalog.iter().any(|session| session.id == id)
                {
                    return false;
                }
                let Some(mut preview) = self
                    .saved_invitations
                    .iter()
                    .find(|preview| {
                        preview.session == id && !preview.retained && preview.received.is_some()
                    })
                    .cloned()
                else {
                    return false;
                };
                let admission = match self.send.enqueue(Request::ResumeInvitation { session: id }) {
                    Ok(admission) => admission,
                    Err(error) => {
                        self.error = error.into();
                        cx.notify();
                        return false;
                    }
                };
                self.invitation_resume = Some(admission);
                self.invitation_link = None;
                preview.paused = true;
                self.open_join_entry(&preview.session, cx);
                self.invitation = Some(preview);
                self.join_status = InvitationState::Checking;
                self.joining = false;
                self.opening = None;
                self.selected = None;
                self.sidebar_session = None;
                self.browser = None;
                self.new_session = None;
                self.personal = None;
                self.error.clear();
                self.refresh_logs(cx);
            }
            Target::Instance(id) => {
                if !self.prepare_browser_navigation(cx) {
                    return false;
                }
                self.applications.instance = Some(id);
                self.refresh_logs(cx);
                self.applications.root_open = false;
                self.applications.selected_role = None;
                self.browser = None;
            }
            Target::Scope { role, volume, session } => {
                let slots = if session {
                    (self.applications.slots_session.as_deref() == self.selected_session_id())
                        .then_some(&self.applications.session_slots)
                } else {
                    (self.applications.slots_app.as_ref() == self.applications.selected.as_ref())
                        .then_some(&self.applications.app_slots)
                };
                let Some(slot) = slots
                    .and_then(|slots| {
                        slots.iter().find(|slot| slot.role == role && slot.volume == volume)
                    })
                    .cloned()
                else {
                    return false;
                };
                if slot.state == AutomaticVolumeState::Unavailable {
                    return false;
                }
                // A received World can lose its last admitted room after the row was drawn.
                let invited_world = !session
                    && role == Role::Root
                    && self
                        .applications
                        .selected
                        .as_ref()
                        .is_some_and(|app| app.publisher != self.account.id);
                let ready = (slot.state == AutomaticVolumeState::Ready && !invited_world)
                    .then(|| self.catalog_volume(volume).cloned())
                    .flatten();
                let Some(volume) = ready else {
                    return self.open_application_scope(role, volume, session, cx);
                };
                if !self.select_scope_volume(volume, role, session, cx) {
                    return false;
                }
                self.applications.pending_scope = None;
                self.applications.root_open = true;
                self.applications.selected_role = Some(role);
                self.applications.scope_in_session = session;
                self.applications.instance = None;
            }
        }
        self.leave_whats_new(cx);
        cx.notify();
        true
    }

    fn select_scope_volume(
        &mut self,
        volume: crate::store::Volume,
        role: Role,
        in_session: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut binding = None;
        if in_session && role == Role::Session {
            let Some(selected) = self.selected_session_id().and_then(|id| {
                self.applications.sessions().iter().find(|session| session.id == id)
            }) else {
                return false;
            };
            if selected.shared_volume.is_some() {
                if selected.shared_volume != Some(volume.id) {
                    return false;
                }
                let Ok(id) = crate::identifier::decode(&selected.id) else { return false };
                binding = Some(id);
            }
        }
        let session = in_session.then(|| self.selected_session_id()).flatten();
        let schema = self.applications.scope_schema(session);
        let selected = self.select_volume_in(volume, binding, schema, cx);
        if selected {
            self.trash_open = false;
        }
        if selected && self.applications.selected_role != Some(role) {
            self.applications.did_navigate();
        }
        selected
    }

    fn open_application_scope(
        &mut self,
        role: Role,
        volume: Id,
        in_session: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.applications.action_busy || !self.prepare_browser_navigation(cx) {
            return false;
        }
        let Some(app) = self.applications.selected.clone() else {
            return false;
        };
        let session = self.selected_session_id().map(str::to_owned);
        let request = if in_session {
            let Some(session) = session.clone() else {
                return false;
            };
            Request::OpenAutomaticVolume { session, role }
        } else {
            Request::OpenAppVolume { app: app.clone(), role }
        };
        self.applications.action_busy = true;
        self.applications.pending_scope = Some((role, volume, in_session));
        let profile = profile_path();
        let account = self.account.id;
        let sender = self.send.clone();
        let work = cx.background_executor().spawn(async move {
            let response = ipc::call_archive(&profile, &request)?;
            if let crate::engine::reply::ArchivedReply::Volume(opened) = response.archived()
                && opened.name.len() > 256
            {
                return Err("Playbit can’t display all the information for this volume.".into());
            }
            match response.into_owned()? {
                Reply::Volume(opened)
                    if opened.id == volume
                        && !opened.name.is_empty()
                        && opened.name.len() <= 256 =>
                {
                    Ok(opened)
                }
                Reply::Error { error } => Err(error.into()),
                _ => Err("Playbit couldn’t open the selected automatic volume.".into()),
            }
        });
        cx.spawn(async move |host, cx| {
            let result: crate::engine::Result<crate::store::Volume> = work.await;
            let _ = host.update(cx, |host, cx| {
                if host.signing_out || !host.send.same_worker(&sender) || host.account.id != account
                {
                    return;
                }
                host.applications.action_busy = false;
                let current = host.applications.pending_scope == Some((role, volume, in_session))
                    && host.applications.selected.as_ref() == Some(&app)
                    && host.selected_session_id() == session.as_deref();
                if current {
                    host.applications.pending_scope = None;
                }
                match result {
                    Ok(opened) if current => {
                        if host.select_scope_volume(opened, role, in_session, cx) {
                            host.applications.root_open = true;
                            host.applications.selected_role = Some(role);
                            host.applications.scope_in_session = in_session;
                            host.applications.instance = None;
                            let slots = if in_session {
                                &mut host.applications.session_slots
                            } else {
                                &mut host.applications.app_slots
                            };
                            if let Some(slot) = slots
                                .iter_mut()
                                .find(|slot| slot.role == role && slot.volume == volume)
                            {
                                slot.state = AutomaticVolumeState::Ready;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(error) => host.error = error.to_string(),
                }
                host.applications.scope_refresh_needed = true;
                host.refresh_application_scopes(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
        true
    }

    pub(super) fn application_stop_target(&self) -> Option<Id> {
        let owner = self.applications.highlighted_instance()?;
        (Some(owner.instance.session.as_str()) == self.selected_session_id() && is_running(owner))
            .then_some(owner.instance.id)
    }

    pub(super) fn toggle_application(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = self.selected_session_id().map(str::to_owned) {
            if let Some(instance) = self.application_stop_target() {
                self.stop_application_instance(session, instance, cx);
            } else {
                self.open_retained_session(session, cx);
            }
            return;
        }
        let app = self
            .applications
            .apps
            .iter()
            .find(|app| Some(&app.identity) == self.applications.selected.as_ref())
            .cloned();
        if let Some(app) = app.filter(|app| app.can_open) {
            self.start_application_session(app, cx);
        }
    }

    fn start_application_session(&mut self, app: Application, cx: &mut Context<Self>) {
        if self.applications.action_busy
            || self.applications.creating
            || self.applications.creation_uncertain(&app.identity)
            || !self.prepare_browser_navigation(cx)
        {
            return;
        }
        let Some(origin) = self.application_creation_view(&app.identity, cx) else { return };
        if self.applications.catalog.len() >= MAX_SESSIONS {
            self.error = format!("Playbit can display up to {MAX_SESSIONS} saved sessions.");
            cx.notify();
            return;
        }
        self.applications.creating = true;
        self.applications.details.cancel();
        let profile = profile_path();
        let account = self.account.id;
        let sender = self.send.clone();
        let identity = app.identity.clone();
        let build = app.build.clone();
        let work = cx.background_executor().spawn(async move {
            let mut socket = match std::os::unix::net::UnixStream::connect(
                profile.join(crate::paths::ENGINE_SOCKET),
            ) {
                Ok(socket) => socket,
                Err(error) => return (false, Err(error.into())),
            };
            let request =
                Request::CreateBuildSession { build: build.clone(), root: None, user: None };
            let result = ipc::call_stream_archive(&mut socket, &request).and_then(|reply| {
                match reply.into_owned()? {
                    Reply::Developer(crate::engine::reply::DeveloperReply::Session(session))
                        if session.creator == account
                            && session.app == identity
                            && session.resolved_build_id == build =>
                    {
                        Ok(session)
                    }
                    _ => {
                        Err("Check the session list to see if the new session was created.".into())
                    }
                }
            });
            (true, result)
        });
        cx.spawn(async move |host, cx| {
            let (connected, result) = work.await;
            let _ = host.update(cx, |host, cx| {
                if host.signing_out || !host.send.same_worker(&sender) || host.account.id != account
                {
                    return;
                }
                host.applications.creating = false;
                match result {
                    Ok(session) => host.open_created_application_session(app, session, origin, cx),
                    Err(error) if !connected => host.error = format!("Playbit couldn’t connect to its local engine. {error}"),
                    Err(error) => {
                        // Only a terminal engine rejection allows a later explicit
                        // Status with no new session to rearm creation.
                        let settled = error.downcast_ref::<ipc::RejectedReply>().is_some();
                        host.error = if !host.applications.register_uncertain_creation(app, settled) {
                            format!("Playbit couldn’t confirm that the app opened. Check the updated session list. {error}")
                        } else if settled {
                            format!("The session may have been created. Select the app again to check its sessions. {error}")
                        } else {
                            format!("The session may still be starting. Check the session list before starting another. {error}")
                        };
                    }
                }
                host.applications.refresh_needed = true;
                host.refresh_application_instances(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn application_creation_view(
        &self,
        app: &AppIdentity,
        cx: &App,
    ) -> Option<CreationView> {
        if self.applications.selected.as_ref() != Some(app)
            || self.selected_session_id().is_some()
            || self.sidebar_volumes
            || self.applications.pending_scope.is_some()
            || self.new_session.is_some()
            || self.personal.is_some()
            || self.invitation.is_some()
            || self.modal_open(cx)
        {
            return None;
        }
        let scope = if self.applications.root_open {
            let browser = self.browser.as_ref()?;
            Some((
                self.applications.selected_role?,
                browser.entity_id(),
                browser.read(cx).interaction_revision,
            ))
        } else {
            None
        };
        Some(CreationView { navigation_revision: self.applications.navigation_revision, scope })
    }

    pub(super) fn open_created_application_session(
        &mut self,
        app: Application,
        session: Session,
        origin: CreationView,
        cx: &mut Context<Self>,
    ) {
        // Retain the creation even when navigation supersedes the foreground launch.
        let select = self.application_creation_view(&app.identity, cx) == Some(origin);
        if !self.sessions.iter().any(|row| row.id == session.id)
            && self.sessions.len() < MAX_SESSIONS
        {
            self.sessions.push(SessionRow {
                app: session.app.clone(),
                reference: String::new(),
                id: session.id.clone(),
                resolved_build_id: session.resolved_build_id.clone(),
                app_name: Some(app.name),
                build_state: crate::engine::builds::BuildState::Ready,
            });
        }
        let id = session.id.clone();
        if !self.applications.catalog.iter().any(|row| row.id == id)
            && self.applications.catalog.len() < MAX_SESSIONS
        {
            self.applications.catalog.push(session);
        }
        self.rebuild_application_list();
        if select {
            self.open_retained_session(id, cx);
        }
    }

    pub(super) fn create_application_instance(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self
            .selected_session_id()
            .and_then(|id| self.applications.catalog.iter().find(|session| session.id == id))
            .cloned()
        else {
            return;
        };
        self.application_instance_action(cx, move |profile| {
            guest_app::launch_confirmed(profile, &session, true, true, Vec::new(), true)
                .map(|receipt| Some(receipt.instance))
        });
    }

    pub(super) fn show_application_instance(
        &mut self,
        session: String,
        instance: Id,
        cx: &mut Context<Self>,
    ) {
        let Some(generation) = self
            .applications
            .owners
            .iter()
            .find(|owner| owner.instance.id == instance && owner.instance.session == session)
            .map(|owner| owner.instance.owner_generation)
        else {
            return;
        };
        self.application_instance_action(cx, move |profile| {
            session::show_instance(profile, session, instance, generation).map(|()| Some(instance))
        });
    }

    pub(super) fn stop_application_instance(
        &mut self,
        session: String,
        instance: Id,
        cx: &mut Context<Self>,
    ) {
        let Some(generation) = self
            .applications
            .owners
            .iter()
            .find(|owner| owner.instance.id == instance && owner.instance.session == session)
            .map(|owner| owner.instance.owner_generation)
        else {
            return;
        };
        self.application_instance_action(cx, move |profile| {
            session::stop_instance(profile, session, instance, generation).map(|()| None)
        });
    }

    pub(super) fn application_instance_action(
        &mut self,
        cx: &mut Context<Self>,
        action: impl FnOnce(&std::path::Path) -> crate::engine::Result<Option<Id>> + Send + 'static,
    ) {
        if self.applications.action_busy {
            return;
        }
        self.applications.action_busy = true;
        let profile = profile_path();
        let session = self.selected_session_id().map(str::to_owned);
        let sender = self.send.clone();
        let account = self.account.id;
        let work = cx.background_executor().spawn(async move { action(&profile) });
        cx.spawn(async move |host, cx| {
            let result = work.await;
            let _ = host.update(cx, |host, cx| {
                if host.signing_out || !host.send.same_worker(&sender) || host.account.id != account
                {
                    return;
                }
                host.applications.action_busy = false;
                match result {
                    Ok(instance) if host.selected_session_id() == session.as_deref() => {
                        host.applications.instance = instance;
                        host.refresh_logs(cx);
                    }
                    Ok(_) => {}
                    Err(error) => host.error = error.to_string(),
                }
                host.applications.refresh_needed = true;
                host.refresh_application_instances(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}
