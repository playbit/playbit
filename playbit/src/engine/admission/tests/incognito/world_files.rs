use super::*;
use crate::{
    engine::guest_host::{GuestHost, Inbox},
    package::{AutomaticVolumeRole as Role, Package, VolumeInitializers},
    runtime::{
        capabilities::Capabilities,
        file_handles::{Resource, Table},
        host::{
            AvailableVolume, Host, HostResult,
            files::{Action, Call, Output},
        },
    },
};
use playbit_api::abi::syscall::Error;
use std::sync::Arc;

fn launch_world(f: &mut Fixture) -> (UnixStream, crate::engine::session_instance::Admission) {
    let store = &f.engine.services.store;
    let declaration = VolumeInitializers::from_json(
        br#"{"session":{"permissions":{"grants":[]},"databases":[],"blobs":[]}}"#,
    )
    .unwrap();
    let package = Package::create(
        "world-files".into(),
        "World Files".into(),
        crate::engine::tests::button_package().wasm().unwrap(),
        Default::default(),
        &declaration,
    )
    .unwrap();
    let package = crate::package::signature::testing::signed(store, package).unwrap();
    let builds = store.profile_path().join(crate::paths::BUILDS);
    std::fs::create_dir_all(&builds).unwrap();
    std::fs::write(builds.join(package.id().unwrap()), package.to_bytes().unwrap()).unwrap();
    store.remember_imported_app(&package).unwrap();
    store.open_app_volume(package.identity().unwrap(), Role::Root).unwrap();
    let lease = launch_package(f, &package, None, vec![]);
    let Reply::IncognitoReady { instance, .. } = next_run_event(f, &lease) else {
        panic!("private run")
    };
    let Reply::InstanceAdmission(claim) =
        f.exchange(Request::InstanceClaim { instance: instance.id })
    else {
        panic!("private claim")
    };
    assert!(claim.session.is_distinct_world(instance.root));
    (lease, claim)
}

struct Guest {
    host: GuestHost,
    inbox: Inbox,
    table: Table,
    caps: Capabilities<()>,
}

impl Guest {
    fn open(
        f: &mut Fixture,
        claim: crate::engine::session_instance::Admission,
    ) -> (Self, Resource) {
        let profile = crate::paths::private_directory(f._directory.path(), "guest").unwrap();
        crate::paths::private_directory(&profile, "control").unwrap();
        std::os::unix::fs::symlink(&f.socket, profile.join(crate::paths::ENGINE_SOCKET)).unwrap();
        let worker = std::thread::spawn(move || {
            let (mut host, inbox) =
                GuestHost::start(profile, claim.context, Arc::new(|| {})).unwrap();
            let volumes = host.prepare_files(claim.volumes, false).unwrap();
            (host, inbox, volumes)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !worker.is_finished() {
            assert!(Instant::now() < deadline, "guest File preparation");
            f.turn();
        }
        let (host, inbox, volumes) = worker.join().unwrap();
        let table = Table::with_capacity(1, host.file_capacity());
        let mut guest = Self { host, inbox, table, caps: Capabilities::new() };
        let root = guest.adopt_world(&volumes);
        (guest, root)
    }

    fn adopt_world(&mut self, volumes: &[AvailableVolume]) -> Resource {
        let roots = self.host.file_roots(volumes).unwrap();
        self.table.replace_roots(&self.caps, volumes, &roots, true).unwrap();
        let world = volumes.iter().find(|volume| volume.is_root).unwrap();
        let alias = self.table.enumerate(&mut self.caps, &[world.id]).unwrap()[0];
        self.table.file(&self.caps, alias).unwrap()
    }

    fn status(&mut self, f: &mut Fixture, root: &Resource) -> HostResult<Arc<Output>> {
        let call = Call { file: root.engine.unwrap(), action: Action::Status };
        let token = self.host.begin_file(1, Arc::new(call), Default::default())?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "File Status completion");
            f.turn();
            if let Some(volumes) = self.inbox.take_volumes() {
                self.adopt_world(&volumes);
            }
            let result = self.host.peek_file(token);
            if !matches!(result, Err(Error::WouldBlock)) {
                self.host.release_file(token, false);
                return result;
            }
        }
    }
}

#[test]
fn guest_reacquires_world_files_after_a_coalesced_authority_withdrawal() {
    let mut f = Fixture::new();
    let store = f.engine.services.store.clone();
    let owner = Access::owner(store.account().id);
    let (_lease, claim) = launch_world(&mut f);
    let world = claim.session.root_volume;
    let context = claim.context;
    let epoch =
        |volumes: &[AvailableVolume]| volumes.iter().find(|v| v.is_root).unwrap().source_epoch;
    let first = epoch(&claim.volumes);
    assert_ne!(first, [0; 16]);
    let (mut guest, old) = Guest::open(&mut f, claim);
    assert!(matches!(guest.status(&mut f, &old).unwrap().as_ref(), Output::Status { .. }));
    store.create_blob(&owner, world, "unrelated", b"source data").unwrap();
    assert_eq!(epoch(&f.engine.instance_volumes(context).unwrap()), first);

    // Process the withdrawal at the engine, without delivering a notice or
    // issuing another root request from the guest until after restoration.
    store.invalidate_authority(&owner, world).unwrap();
    f.engine.maintain_incognito().unwrap();
    f.engine.maintain_files().unwrap();
    store.restore_test_catalog_authority(world);
    f.engine.maintain_incognito().unwrap();
    f.engine.maintain_files().unwrap();
    let restored = epoch(&f.engine.instance_volumes(context).unwrap());
    assert_ne!(restored, first);
    let deadline = Instant::now() + Duration::from_secs(10);
    let new = loop {
        assert!(Instant::now() < deadline, "restored grant reaches the guest");
        f.turn();
        if let Some(volumes) = guest.inbox.take_volumes() {
            let root = guest.adopt_world(&volumes);
            if epoch(&volumes) == restored {
                break root;
            }
        }
    };
    assert_ne!(old.engine, new.engine);
    assert_eq!(guest.table.authorize_resource(&old, false), Err(Error::AccessDenied));
    assert_eq!(guest.status(&mut f, &old), Err(Error::AccessDenied));
    assert!(matches!(guest.status(&mut f, &new).unwrap().as_ref(), Output::Status { .. }));
}
