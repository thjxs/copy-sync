#import <AppKit/AppKit.h>
#import <CoreServices/CoreServices.h>
#import <UserNotifications/UserNotifications.h>

static void fail(NSString *message) {
    fprintf(stderr, "%s\n", message.UTF8String);
    exit(EXIT_FAILURE);
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        // Opening a delivered notification can also launch this app.
        if (argc != 3) return 0;
        // Replacing files inside the bundle doesn't change the .app directory's
        // modification date. Launch Services can otherwise keep the old icon.
        if (getenv("COPY_SYNC_REGISTER_APP")) {
            NSURL *url = NSBundle.mainBundle.bundleURL;
            OSStatus status = LSRegisterURL((__bridge CFURLRef)url, true);
            if (status != noErr) {
                fail([NSString stringWithFormat:@"Could not register copy-sync.app (%d)", (int)status]);
            }
        }
        [NSApplication sharedApplication];
        [NSApp finishLaunching];

        UNMutableNotificationContent *content = [UNMutableNotificationContent new];
        content.title = @(argv[1]);
        content.body = @(argv[2]);
        UNNotificationRequest *request =
            [UNNotificationRequest requestWithIdentifier:NSUUID.UUID.UUIDString
                                                content:content
                                                trigger:nil];

        UNUserNotificationCenter *center = UNUserNotificationCenter.currentNotificationCenter;
        // The first permission prompt may be left unanswered.
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 60 * NSEC_PER_SEC),
                       dispatch_get_main_queue(), ^{
            fail(@"Notification timed out. Check System Settings > Notifications > copy-sync");
        });
        void (^send)(void) = ^{
            [center addNotificationRequest:request withCompletionHandler:^(NSError *error) {
                if (error) fail(error.localizedDescription);
                exit(EXIT_SUCCESS);
            }];
        };
        [center getNotificationSettingsWithCompletionHandler:^(UNNotificationSettings *settings) {
            if (settings.authorizationStatus == UNAuthorizationStatusDenied) {
                fail(@"Allow copy-sync in System Settings > Notifications");
            }
            if (settings.authorizationStatus == UNAuthorizationStatusAuthorized) {
                send();
                return;
            }
            [center requestAuthorizationWithOptions:UNAuthorizationOptionAlert
                                  completionHandler:^(BOOL granted, NSError *error) {
                if (error) fail([@"Notification permission: " stringByAppendingString:error.localizedDescription]);
                if (!granted) fail(@"Allow copy-sync in System Settings > Notifications");
                send();
            }];
        }];
        [NSApp run];
    }
    return 0;
}
