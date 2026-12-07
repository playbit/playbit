#!/bin/sh
# Explicit Phase 1 fixtures; normal app builds contain no starter or seed entry point.
set -eu
cd "$(dirname "$0")/../../.."
mode=${1:?Usage: qualify.sh simulator|device corrupt-store|shared-note|note-profile|note-account|note-session-editing|note-sessions|note-new-session|note-sign-in|note-controls|note-surface|note-consent|note-consent-details|note-consent-pending|note-logs|note-logs-failure|list-text|note-invitation|note-invitation-entry|note-invitation-cancel|ui-gallery|micro-kart|micro-kart-invalid-scene}
app=${2:?Usage: qualify.sh simulator|device corrupt-store|shared-note|note-profile|note-account|note-session-editing|note-sessions|note-new-session|note-sign-in|note-controls|note-surface|note-consent|note-consent-details|note-consent-pending|note-logs|note-logs-failure|list-text|note-invitation|note-invitation-entry|note-invitation-cancel|ui-gallery|micro-kart|micro-kart-invalid-scene}
case "$app" in
    shared-note) test_case=testSharedNoteFileSaveSurvivesRestart ;;
    corrupt-store) test_case=testCorruptStoreCanResetAndOpenAgain; app=shared-note ;;
    note-profile) test_case=testDisplayNameSavesOfflineAndBackDiscardsDraft; app=shared-note ;;
    note-account) test_case=testAccountSignOutPreservesLocalSessionsAcrossRestart; app=shared-note ;;
    note-session-editing) test_case=testSessionEditingReordersAndLeavesOnlyOneLocalEntry; app=shared-note ;;
    note-sessions) test_case=testNamedSessionsKeepRootDistinctionsAndIdentityAfterRestart; app=shared-note ;;
    note-new-session) test_case=testNewSessionOffersSignInAndJoinWithoutChangingLocalSessions; app=shared-note ;;
    note-sign-in) test_case=testSignInPresentationKeepsLocalNavigationAvailable; app=shared-note ;;
    note-controls) test_case=testNoteDraftAndSaveControls; app=shared-note ;;
    note-surface) test_case=testNoteSurfaceChangesPreserveFocusedDraftAndData; app=shared-note ;;
    note-consent) test_case=testPersonalConsentPreservesGuestDraftAndSavedChoices; app=shared-note ;;
    note-consent-details) test_case=testSessionDetailsShowsSavedPersonalAccessAndRevocation; app=shared-note ;;
    note-consent-pending) test_case=testPendingPersonalConsentDisablesEditsAndCannotDismissAnotherChooser; app=shared-note ;;
    note-logs) test_case=testNoteLogsShowActualRepeatedOutputAndKeepDraft; app=shared-note ;;
    note-logs-failure) test_case=testLogFailureKeepsSnapshotAndCanReopen; app=shared-note ;;
    list-text) test_case=testListNativeSelectionAndClipboard; app=little-list ;;
    note-invitation) test_case=testInvitationPauseSurvivesRestartAndResumeOnlyObserves; app=shared-note ;;
    note-invitation-entry) test_case=testInvitationSheetKeepsFailedDraftAndCancels; app=shared-note ;;
    note-invitation-cancel) test_case=testInvitationSheetCancelSuppressesLatePreview; app=shared-note ;;
    ui-gallery) test_case=testBasicControlsGallery ;;
    micro-kart-invalid-scene) test_case=testMalformedCanvasRetainsPriorSceneAndCanReopen; app=micro-kart ;;
    micro-kart) test_case=testMicroKartCanvasRespondsToTouchAndFrames ;;
    *) echo 'Expected corrupt-store, shared-note, note-profile, note-account, note-session-editing, note-sessions, note-new-session, note-sign-in, note-controls, note-surface, note-consent, note-consent-details, note-consent-pending, note-logs, note-logs-failure, list-text, note-invitation, note-invitation-entry, note-invitation-cancel, ui-gallery, micro-kart or micro-kart-invalid-scene' >&2; exit 2 ;;
esac
case "$mode" in
    simulator)
        : "${SIMULATOR_ID:?Set SIMULATOR_ID to an installed iPhone simulator UDID}"
        rust_target=aarch64-apple-ios-sim
        platform=iphonesimulator
        destination="platform=iOS Simulator,id=$SIMULATOR_ID"
        set -- CODE_SIGN_IDENTITY=-
        ;;
    device)
        : "${IOS_DEVICE_ID:?Set IOS_DEVICE_ID to the connected iPhone UDID}"
        : "${ARCHIPELAGO_APP_ID:?Set ARCHIPELAGO_APP_ID to a reviewed, registered company qualification identifier}"
        rust_target=aarch64-apple-ios
        platform=iphoneos
        destination="platform=iOS,id=$IOS_DEVICE_ID"
        set -- -allowProvisioningUpdates DEVELOPMENT_TEAM=KBJTKLMMGM
        ;;
    *) echo 'Expected simulator or device' >&2; exit 2 ;;
esac
if [ "$test_case" = testNamedSessionsKeepRootDistinctionsAndIdentityAfterRestart ]; then
    set -- "$@" -only-testing:ArchipelagoUITests/Phase1Tests/testSharedNoteSessionBeyondTestingToolbarOpensDetails
fi
if [ "$test_case" = testListNativeSelectionAndClipboard ]; then
    set -- "$@" \
        -only-testing:ArchipelagoUITests/Phase1Tests/testSiblingScrollViewsShareTheRowAfterResizing \
        -only-testing:ArchipelagoUITests/Phase1Tests/testColumnSharesViewportHeightAroundNestedFixedControls \
        -only-testing:ArchipelagoUITests/Phase1Tests/testStatusBarTargetFollowsPageAndListDragsAcrossSceneUpdates \
        -only-testing:ArchipelagoUITests/Phase1Tests/testArtworkEdgeReappearsAfterScrolling
fi
run_id="r$(date -u +%Y%m%dT%H%M%SZ)"
app_name=$(printf '%s' "$app" | tr -d '-')
app_id=${ARCHIPELAGO_APP_ID:-playbit.phase1.$app_name.$run_id}
evidence="${TMPDIR:-/tmp}/playbit-ios-$mode-$app-$run_id"
mkdir -p "$evidence" "playbit/platform/ios/Generated/$platform"
sh playbit/platform/macos/package.sh release
python3 playbit/platform/ios/prepare-fixture.py "$app" playbit/platform/ios/Generated/starter.pbapp \
    --kit target/release/Playbit.app --profile release --qualification > "$evidence/bundle.json"
sh playbit/platform/ios/build-rust.sh "$rust_target" ios,phase1-qualification
shasum -a 256 "playbit/platform/ios/Generated/$platform/libplaybit.a" playbit/platform/ios/Generated/starter.pbapp > "$evidence/artifacts.sha256"
xcodebuild -project playbit/platform/ios/Archipelago.xcodeproj -scheme Archipelago -configuration Release \
    -destination "$destination" -derivedDataPath "$evidence/DerivedData" -resultBundlePath "$evidence/result.xcresult" \
    -only-testing:"ArchipelagoUITests/Phase1Tests/$test_case" -parallel-testing-enabled NO \
    ARCHS=arm64 ONLY_ACTIVE_ARCH=YES CODE_SIGNING_ALLOWED=YES "ARCHIPELAGO_APP_ID=$app_id" \
    PLAYBIT_QUALIFICATION=PHASE1_QUALIFICATION PLAYBIT_KEYCHAIN_ACCESS_GROUP= EXCLUDED_SOURCE_FILE_NAMES= "$@" test > "$evidence/test.log" 2>&1 || {
        tail -70 "$evidence/test.log"; exit 1;
    }
xcrun xcresulttool export attachments --path "$evidence/result.xcresult" --output-path "$evidence/screenshots"
xcrun xcresulttool export diagnostics --path "$evidence/result.xcresult" --output-path "$evidence/diagnostics"
printf 'Verified %s on %s. Evidence: %s\n' "$app" "$mode" "$evidence"
