// The distributed GUI must be able to explain a misplaced bundle before any
// Playbit runtime, profile, or engine initialization succeeds.
#import <AppKit/AppKit.h>

bool playbit_check_install_location(void) {
    @autoreleasepool {
        NSString *bundle = NSBundle.mainBundle.bundlePath.stringByResolvingSymlinksInPath;
        NSString *parent = bundle.stringByDeletingLastPathComponent;
        if ([parent isEqualToString:@"/Applications"]) return true;
        NSString *personal = [NSHomeDirectory() stringByAppendingPathComponent:@"Applications"];
        if ([parent isEqualToString:personal.stringByResolvingSymlinksInPath]) return true;

        // These invocations have a waiting caller and never open the main GUI.
        NSArray<NSString *> *args = NSProcessInfo.processInfo.arguments;
        NSString *command = args.count > 1 ? args[1] : nil;
        if ([command isEqualToString:@"--file-provider-drives"] ||
            [command isEqualToString:@"--file-provider-domains"] ||
            [command isEqualToString:@"--file-provider-retire"] ||
            [command isEqualToString:@"--apply-update"] ||
            [command isEqualToString:@"--refresh-guest-apps"]) {
            return true;
        }

        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        [app finishLaunching];
        [app activate];
        NSAlert *alert = [[NSAlert alloc] init];
        alert.messageText = @"Move Playbit to Applications";
        alert.informativeText = @"Quit Playbit, move it to your Applications folder in Finder, "
                                 "then open it from there.";
        [alert addButtonWithTitle:@"Quit"];
        [alert runModal];
        return false;
    }
}
