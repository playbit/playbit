//! Only this background preparation may borrow the source account and its read transport.
use super::*;
use crate::{
    engine::{build_download, builds, remote::NetworkHandles, reply::AppResponse},
    network::ap::{
        operation::{AppState, ServiceRequest},
        service_client,
    },
    package::{AutomaticVolumeRole, Package},
    runtime::Runtime,
    store::{
        Access, BuildSelector, IncognitoPreparation, SessionCreation, volume_index::BlobVersion,
    },
};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::Path,
    time::{Duration, Instant},
};

pub(super) struct Preparation {
    pub(super) cancel: Canceled,
    pub(super) claimed: AtomicBool,
    pub(super) dirty: Arc<AtomicBool>,
    pub(super) wake: Arc<Wake>,
    pub(super) notice: Mutex<Option<String>>,
    pub(super) source: Arc<LocalStore>,
    network: NetworkHandles,
    runtime: Runtime,
    last: Mutex<Option<(Id, u64, Instant)>>,
}
impl Selection {
    pub(super) fn validate(&self) -> Result<()> {
        match self {
            Selection::Bundle(path) if !path.is_absolute() || path.as_os_str().len() > 4096 => {
                Err("Expected an absolute incognito bundle path within 4096 bytes".into())
            }
            Selection::Build(id) if !crate::identifier::valid(id, 32) => {
                Err("Invalid build ID".into())
            }
            Selection::App(app) => app.validate().map_err(Into::into),
            _ => Ok(()),
        }
    }
}
impl Preparation {
    pub(super) fn new(engine: &Engine) -> Self {
        Self {
            cancel: Default::default(),
            claimed: AtomicBool::new(false),
            dirty: Default::default(),
            wake: engine.completion.wake.clone(),
            notice: Default::default(),
            source: engine.services.store.clone(),
            network: engine.network.clone(),
            runtime: engine.runtime.clone(),
            last: Default::default(),
        }
    }
    fn say(&self, message: String) {
        let previous = self.notice.lock().expect("private progress mutex").replace(message);
        if previous.is_none() {
            self.wake.notify();
        }
    }
    fn check(&self) -> crate::store::Result<()> {
        if self.cancel.raised() {
            return Err(crate::store::Error::System("Incognito run ended".into()));
        }
        Ok(())
    }
    pub(super) fn start(
        &self,
        selector: Selection,
        root: Option<Id>,
        user: Option<Id>,
        grants: Vec<PersonalVolumeGrant>,
        cleanup: mpsc::Sender<IncognitoCleanup>,
    ) -> Result<Prepared> {
        self.check()?;
        self.say("Preparing incognito run".into());
        let parent = crate::paths::private_directory(
            self.source.profile_path(),
            crate::paths::INCOGNITO_RUNS,
        )?;
        let instance = Id::generate()?;
        let path = parent.join(instance.to_string());
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let wake = self.wake.clone();
        let dirty = self.dirty.clone();
        let store = Arc::new(self.source.open_incognito_with_wake(&path, cleanup, move || {
            dirty.store(true, Ordering::Release);
            wake.notify();
        })?);
        let package = self.package(selector, &path)?;
        let app = package.identity()?.clone();
        let build = package.id()?;
        let creation = SessionCreation {
            root_volume: match root {
                Some(id) => id,
                None => app.volume_id(AutomaticVolumeRole::Root, None, None, None)?,
            },
            user_volume: user,
            app,
            resolved_build_id: build.clone(),
            selector: BuildSelector::Exact { build_id: build },
            sync_shared: root.is_none()
                && package.initializers().declares(AutomaticVolumeRole::Session),
        };
        let session = self.source.prepare_incognito(&store, creation, &package, &grants, self)?;
        self.check()?;
        let grants = grants
            .into_iter()
            .filter(|g| g.volume != session.root_volume && Some(g.volume) != session.shared_volume)
            .collect();
        Ok(Prepared {
            instance,
            services: Services::from_private_store(path, store),
            session,
            grants,
        })
    }
    pub(super) fn package(&self, selector: Selection, path: &Path) -> Result<Package> {
        let (source, expected_build, expected_app) = match selector {
            Selection::Bundle(source) => (source, None, None),
            Selection::Build(id) => (self.build(&id, path)?, Some(id), None),
            Selection::App(app) => {
                let found: AppResponse =
                    serde_json::from_value(self.request(&ServiceRequest::GetApp {
                        operation_id: Id::generate()?.to_string(),
                        app: app.clone(),
                    })?)?;
                let active = found
                    .app
                    .filter(|record| record.state == AppState::Active && record.identity == app)
                    .ok_or("App is unavailable for an incognito run")?;
                (self.build(&active.build_id, path)?, Some(active.build_id), Some(app))
            }
        };
        self.check()?;
        let package = Package::open(&source)?;
        let build = package.id()?;
        if expected_build.as_ref().is_some_and(|expected| expected != &build) {
            return Err("Selected build differs from the requested content hash".into());
        }
        let package = self.authenticate(package, &source, &build)?;
        if expected_app.as_ref().is_some_and(|app| package.identity().ok() != Some(app)) {
            return Err("Selected build belongs to another app".into());
        }
        self.check()?;
        let cache = crate::engine::compiled_cache::Cache::open(path)?;
        self.runtime.clone().with_cache(Arc::new(cache)).validate_guest(&package.wasm()?)?;
        Ok(package)
    }

    fn authenticate(&self, package: Package, source: &Path, build: &str) -> Result<Package> {
        let now = crate::store::now_unix_secs;
        let connection = match self.source.authenticate_package(package.clone(), now()) {
            Ok(authenticated) => return Ok(authenticated),
            Err(error) => self.connection().map_err(|_| error)?,
        };
        let refresh = builds::refresh_downloaded_publisher(
            &connection,
            self.source.clone(),
            source.to_owned(),
            build.to_owned(),
        );
        self.network.runtime.block_on(async {
            tokio::select! {
                biased;
                () = self.cancel.raising() => Err("Incognito preparation canceled".into()),
                result = tokio::time::timeout(Duration::from_secs(60), refresh) => result?,
            }
        })?;
        if let Ok(authenticated) = self.source.authenticate_package(package.clone(), now()) {
            return Ok(authenticated);
        }
        let answer = self.request(&ServiceRequest::GetBuildIdentity {
            operation_id: Id::generate()?.to_string(),
            build_id: build.to_owned(),
        })?;
        let receipt: Vec<u8> = serde_json::from_value(answer["admission"].clone())?;
        self.source.cache_package_admission(&receipt, crate::identifier::decode(build)?, now())?;
        self.source.authenticate_package(package, now())
    }
    fn build(&self, id: &str, private: &Path) -> Result<PathBuf> {
        if !crate::identifier::valid(id, 32) {
            return Err("Invalid incognito build ID".into());
        }
        let cached = self.source.profile_path().join(crate::paths::BUILDS).join(id);
        if cached.try_exists()? {
            return Ok(cached);
        }
        let path = private.join(crate::paths::BUILDS).join(id);
        let connection = self.connection()?;
        self.say(format!("Downloading build {id}"));
        self.network.runtime.block_on(build_download::download(
            &connection,
            id,
            &path,
            Some(&self.cancel),
        ))?;
        Ok(path)
    }
    fn connection(&self) -> Result<Arc<crate::network::ap::ApConnection>> {
        self.network.runtime.block_on(
            self.network.blobs.incognito_connection(&self.network.connection_status, &self.cancel),
        )
    }

    fn request(&self, request: &ServiceRequest) -> Result<serde_json::Value> {
        let connection = self.connection()?;
        self.network.runtime.block_on(async {
            let response = service_client::request(&connection, request);
            tokio::select! {
                biased;
                () = self.cancel.raising() => Err("Incognito preparation canceled".into()),
                result = tokio::time::timeout(Duration::from_secs(60), response) => {
                    result??.data.ok_or_else(|| "Missing AP response data".into())
                }
            }
        })
    }
    pub(super) fn replace(
        &self,
        store: &LocalStore,
        session: &Session,
        bundle: PathBuf,
    ) -> Result<Reply> {
        let package = self.package(Selection::Bundle(bundle), store.profile_path())?;
        self.check()?;
        let selected = self.source.update_incognito_build(store, session, &package)?;
        Ok(Reply::Developer(crate::engine::reply::DeveloperReply::Updated {
            session: selected.id,
            build_id: package.id()?,
            update: None,
            resolved_build_id: Some(selected.resolved_build_id),
        }))
    }
    pub(super) fn mount(&self, store: &LocalStore, volumes: &[Id]) -> Result<()> {
        self.check()?;
        self.source.capture_incognito_mounts(store, volumes, self)?;
        self.check()?;
        Ok(())
    }
}
impl IncognitoPreparation for Preparation {
    fn progress(&self, volume: Id, copied: u64) -> crate::store::Result<()> {
        self.check()?;
        let mut last = self.last.lock().expect("private progress timestamp");
        let now = Instant::now();
        let changed = last.is_none_or(|(id, _, _)| id != volume);
        if changed {
            *last = Some((volume, 0, now));
        }
        let (_, total, time) = last.as_mut().expect("initialized current volume progress");
        *total = total.saturating_add(copied);
        if changed || time.elapsed() >= Duration::from_millis(100) {
            self.say(format!("Preparing volume {volume} ({total} bytes processed)"));
            *time = now;
        }
        Ok(())
    }
    fn fetch_blob(
        &self,
        access: &Access,
        version: &BlobVersion,
        destination: &mut fs::File,
    ) -> crate::store::Result<()> {
        self.check()?;
        self.say(format!(
            "Downloading {} bytes for volume {}",
            version.len_bytes, version.address.volume
        ));
        self.network
            .blobs
            .fetch_incognito(
                &self.source,
                access,
                version,
                destination,
                self.connection().map_err(|e| crate::store::Error::System(e.to_string()))?,
                &self.cancel,
            )
            .map_err(|error| {
                crate::store::Error::System(format!("Could not obtain snapshot blob: {error}"))
            })?;
        self.check()
    }
}
