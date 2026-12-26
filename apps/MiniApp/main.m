#import <Cocoa/Cocoa.h>
int main(int argc, const char * argv[]) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        NSWindow *win = [[NSWindow alloc] initWithContentRect:NSMakeRect(100,100,400,200)
            styleMask:(NSWindowStyleMaskTitled|NSWindowStyleMaskClosable|NSWindowStyleMaskResizable)
            backing:NSBackingStoreBuffered defer:NO];
        [win setTitle:@"MiniApp (arm64 on Intel via tl)"];
        NSTextField *label = [[NSTextField alloc] initWithFrame:NSMakeRect(20,70,360,40)];
        [label setStringValue:@"Hello from arm64 .app via TranslationLayer"];
        [label setBezeled:NO]; [label setDrawsBackground:NO];
        [win.contentView addSubview:label];
        [win makeKeyAndOrderFront:nil];
        [app activateIgnoringOtherApps:YES];
        [app run];
    }
    return 0;
}
