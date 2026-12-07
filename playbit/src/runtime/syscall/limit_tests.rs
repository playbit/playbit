//! Discovery and admission use the same fixed instance limits.
use super::*;
use playbit_api::abi::environment::HostLimit;
struct SceneHost(u32);
impl Host for SceneHost {
    fn supported_operations(&self) -> &[Opcode] {
        &[]
    }
    fn view_bytes_limit(&self) -> u32 {
        self.0
    }
}
#[test]
fn scene_byte_limit_is_fixed_and_rejection_preserves_the_accepted_scene() {
    // Exact admission succeeds; even malformed oversized input is rejected by
    // size before decoding, without replacing the previous view or its bytes.
    let (original, _, _) = fixture();
    let mut encoder_state = playbit_api::context::ContextState::default();
    let mut encoder = encoder_state.view();
    encoder.column_start();
    encoder.column_end();
    let scene = encoder.finish();
    let limit = scene.len() as u32;
    let mut small = State::new(original.context.clone(), Box::new(SceneHost(limit))).unwrap();
    let large = State::new(original.context.clone(), Box::new(SceneHost(8192))).unwrap();
    assert_eq!(environment::host_limit(&small, HostLimit::ViewBytes as u32), Ok(limit as i32));
    assert_eq!(environment::host_limit(&large, HostLimit::ViewBytes as u32), Ok(8192));
    control::view_submit(&mut small, &scene).unwrap();
    let accepted = small.view.clone();
    small.host = Box::new(SceneHost(8192));
    assert_eq!(environment::host_limit(&small, HostLimit::ViewBytes as u32), Ok(limit as i32));
    assert_eq!(
        control::view_submit(&mut small, &vec![0; scene.len() + 1]),
        Err(HostError::LimitExceeded)
    );
    assert_eq!(small.view, accepted);
    assert_eq!(small.view_bytes.as_deref(), Some(scene.as_slice()));
    small.assert_invariants();
}
#[test]
fn invalid_scene_byte_limits_reject_instantiation() {
    // A configured ceiling must be positive, representable as i32 and no
    // larger than the shared ABI; it is checked before any guest callback.
    let (original, _, _) = fixture();
    for limit in [0, abi::MAX_CALL_BYTES as u32 + 1, u32::MAX] {
        assert!(State::new(original.context.clone(), Box::new(SceneHost(limit))).is_err());
    }
}
