#import <Cocoa/Cocoa.h>
#import <dispatch/dispatch.h>
#import <stdio.h>
#import <unistd.h>

// Optional Pokrov menu bar helper. It polls the runtime health endpoint,
// paints a colored status dot, and drives the ai.pokrov.runtime LaunchAgent
// through /bin/launchctl. Built with ARC and the system Cocoa framework.

static NSString *const PokrovDefaultHealthURL = @"http://127.0.0.1:18080/health";
static NSString *const PokrovServiceLabel = @"ai.pokrov.runtime";
static NSString *const PokrovStatusItemAutosaveName = @"ai.pokrov.menubar";
static const NSTimeInterval PokrovRefreshInterval = 2.0;
static const NSTimeInterval PokrovRequestTimeout = 1.5;

typedef NS_ENUM(NSInteger, PokrovHealthState) {
    PokrovHealthStateRunning,
    PokrovHealthStateDegraded,
    PokrovHealthStateStopped,
};

typedef NS_ENUM(NSInteger, PokrovServiceAction) {
    PokrovServiceActionStart,
    PokrovServiceActionStop,
    PokrovServiceActionRestart,
};

static NSString *PokrovHealthLabel(PokrovHealthState state) {
    switch (state) {
        case PokrovHealthStateRunning:
            return @"Pokrov: running";
        case PokrovHealthStateDegraded:
            return @"Pokrov: degraded";
        case PokrovHealthStateStopped:
            return @"Pokrov: stopped";
    }
    return @"Pokrov: stopped";
}

static NSColor *PokrovHealthColor(PokrovHealthState state) {
    switch (state) {
        case PokrovHealthStateRunning:
            return [NSColor systemGreenColor];
        case PokrovHealthStateDegraded:
            return [NSColor systemOrangeColor];
        case PokrovHealthStateStopped:
            return [NSColor systemRedColor];
    }
    return [NSColor systemRedColor];
}

static NSImage *PokrovHealthImage(PokrovHealthState state) {
    NSColor *color = PokrovHealthColor(state);
    NSImage *image = [[NSImage alloc] initWithSize:NSMakeSize(18.0, 18.0)];
    [image lockFocus];
    [color setFill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(1.0, 1.0, 16.0, 16.0)] fill];

    NSDictionary<NSAttributedStringKey, id> *attributes = @{
        NSFontAttributeName: [NSFont boldSystemFontOfSize:11.0],
        NSForegroundColorAttributeName: [NSColor whiteColor],
    };
    NSSize textSize = [@"P" sizeWithAttributes:attributes];
    [@"P" drawAtPoint:NSMakePoint((18.0 - textSize.width) / 2.0,
                                  (18.0 - textSize.height) / 2.0)
       withAttributes:attributes];
    [image unlockFocus];
    image.template = NO;
    return image;
}

static NSString *PokrovTrimmedString(NSString *value) {
    if (!value) {
        return @"";
    }
    return [value stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
}

static NSURL *PokrovValidatedURL(NSString *text) {
    NSString *trimmed = PokrovTrimmedString(text);
    if (trimmed.length == 0) {
        return nil;
    }
    NSURL *url = [NSURL URLWithString:trimmed];
    if (!url) {
        return nil;
    }
    NSString *scheme = url.scheme.lowercaseString;
    if (!([scheme isEqualToString:@"http"] || [scheme isEqualToString:@"https"])) {
        return nil;
    }
    if (url.host.length == 0) {
        return nil;
    }
    return url;
}

@interface PokrovMenuBarController : NSObject <NSApplicationDelegate>
- (instancetype)initWithHealthURLText:(NSString *)healthURLText;
@end

@interface PokrovMenuBarController ()
@property (nonatomic, copy) NSString *healthURLText;
@property (nonatomic, strong) NSURL *healthURL;
@property (nonatomic, strong) NSStatusItem *statusItem;
@property (nonatomic, strong) NSMenuItem *statusMenuItem;
@property (nonatomic, strong) NSURLSession *session;
@property (nonatomic, strong) NSTimer *timer;
@property (nonatomic, assign) BOOL requestInFlight;
@property (nonatomic, assign) BOOL hasState;
@property (nonatomic, assign) PokrovHealthState lastState;

- (void)configureStatusItem;
- (void)configureSession;
- (void)applyState:(PokrovHealthState)state;
- (void)refresh;
- (void)openHealth:(id)sender;
- (void)startService:(id)sender;
- (void)stopService:(id)sender;
- (void)restartService:(id)sender;
- (void)showLogs:(id)sender;
- (void)quitMenuBar:(id)sender;
- (void)performServiceAction:(PokrovServiceAction)action;
- (void)bootstrapServiceForAction:(NSString *)actionName;
- (void)runServiceCommand:(NSArray<NSString *> *)arguments actionName:(NSString *)actionName;
- (NSDictionary<NSString *, id> *)runLaunchctl:(NSArray<NSString *> *)arguments;
- (NSString *)serviceDomain;
- (NSString *)serviceTarget;
- (NSString *)servicePlistPath;
- (void)showErrorWithMessage:(NSString *)message detail:(NSString *)detail;
@end

@implementation PokrovMenuBarController

- (instancetype)initWithHealthURLText:(NSString *)healthURLText {
    self = [super init];
    if (self) {
        _healthURLText = [healthURLText copy] ?: [PokrovDefaultHealthURL copy];
        _healthURL = PokrovValidatedURL(_healthURLText);
        _lastState = PokrovHealthStateStopped;
        _hasState = NO;
    }
    return self;
}

- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;

    [self configureStatusItem];
    [self configureSession];
    [self applyState:PokrovHealthStateStopped];
    [self refresh];

    __weak typeof(self) weakSelf = self;
    self.timer = [NSTimer timerWithTimeInterval:PokrovRefreshInterval
                                        repeats:YES
                                          block:^(NSTimer *timer) {
        (void)timer;
        [weakSelf refresh];
    }];
    [[NSRunLoop mainRunLoop] addTimer:self.timer forMode:NSRunLoopCommonModes];
}

- (void)applicationWillTerminate:(NSNotification *)notification {
    (void)notification;
    [self.timer invalidate];
    self.timer = nil;
    [self.session invalidateAndCancel];
    self.session = nil;
}

- (void)configureStatusItem {
    // macOS 26 places a new item at the left edge of the status area. On a
    // notched display that slot can be under the notch, where the item is
    // created but never drawn. Seed a preferred position only when the user
    // has not chosen one: 0 means the rightmost slot.
    NSString *preferredPositionKey = [NSString stringWithFormat:
            @"NSStatusItem Preferred Position %@", PokrovStatusItemAutosaveName];
    NSUserDefaults *defaults = [NSUserDefaults standardUserDefaults];
    if ([defaults objectForKey:preferredPositionKey] == nil) {
        [defaults setInteger:0 forKey:preferredPositionKey];
        [defaults synchronize];
    }

    self.statusItem = [[NSStatusBar systemStatusBar] statusItemWithLength:NSSquareStatusItemLength];
    self.statusItem.autosaveName = PokrovStatusItemAutosaveName;

    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"Pokrov"];

    self.statusMenuItem = [[NSMenuItem alloc] initWithTitle:PokrovHealthLabel(PokrovHealthStateStopped)
                                                     action:nil
                                              keyEquivalent:@""];
    self.statusMenuItem.enabled = NO;
    [menu addItem:self.statusMenuItem];

    NSMenuItem *openHealth = [[NSMenuItem alloc] initWithTitle:@"Open health"
                                                        action:@selector(openHealth:)
                                                 keyEquivalent:@""];
    openHealth.target = self;
    [menu addItem:openHealth];

    [menu addItem:[NSMenuItem separatorItem]];

    NSMenuItem *start = [[NSMenuItem alloc] initWithTitle:@"Start service"
                                                   action:@selector(startService:)
                                            keyEquivalent:@""];
    start.target = self;
    [menu addItem:start];

    NSMenuItem *stop = [[NSMenuItem alloc] initWithTitle:@"Stop service"
                                                  action:@selector(stopService:)
                                           keyEquivalent:@""];
    stop.target = self;
    [menu addItem:stop];

    NSMenuItem *restart = [[NSMenuItem alloc] initWithTitle:@"Restart service"
                                                     action:@selector(restartService:)
                                              keyEquivalent:@""];
    restart.target = self;
    [menu addItem:restart];

    [menu addItem:[NSMenuItem separatorItem]];

    NSMenuItem *logs = [[NSMenuItem alloc] initWithTitle:@"Show logs"
                                                  action:@selector(showLogs:)
                                           keyEquivalent:@""];
    logs.target = self;
    [menu addItem:logs];

    NSMenuItem *quit = [[NSMenuItem alloc] initWithTitle:@"Quit menu bar"
                                                  action:@selector(quitMenuBar:)
                                           keyEquivalent:@""];
    quit.target = self;
    [menu addItem:quit];

    self.statusItem.menu = menu;
}

- (void)configureSession {
    NSURLSessionConfiguration *configuration = [NSURLSessionConfiguration ephemeralSessionConfiguration];
    configuration.timeoutIntervalForRequest = PokrovRequestTimeout;
    configuration.timeoutIntervalForResource = PokrovRequestTimeout + 0.5;
    configuration.waitsForConnectivity = NO;
    configuration.requestCachePolicy = NSURLRequestReloadIgnoringLocalCacheData;
    self.session = [NSURLSession sessionWithConfiguration:configuration];
}

- (void)applyState:(PokrovHealthState)state {
    if (self.hasState && state == self.lastState) {
        return;
    }
    self.hasState = YES;
    self.lastState = state;

    NSString *label = PokrovHealthLabel(state);
    self.statusItem.button.image = PokrovHealthImage(state);
    self.statusItem.button.toolTip = label;
    self.statusMenuItem.title = label;
}

- (void)refresh {
    if (!self.session || !self.healthURL) {
        [self applyState:PokrovHealthStateStopped];
        return;
    }
    if (self.requestInFlight) {
        return;
    }
    self.requestInFlight = YES;

    NSMutableURLRequest *request = [NSMutableURLRequest requestWithURL:self.healthURL
                                                            cachePolicy:NSURLRequestReloadIgnoringLocalCacheData
                                                        timeoutInterval:PokrovRequestTimeout];
    request.HTTPMethod = @"GET";

    __weak typeof(self) weakSelf = self;
    NSURLSessionDataTask *task = [self.session dataTaskWithRequest:request
                                                 completionHandler:^(NSData *data, NSURLResponse *response, NSError *error) {
        (void)data;
        PokrovHealthState state;
        if (error) {
            state = PokrovHealthStateStopped;
        } else if ([response isKindOfClass:[NSHTTPURLResponse class]]) {
            NSInteger statusCode = ((NSHTTPURLResponse *)response).statusCode;
            state = (statusCode == 200) ? PokrovHealthStateRunning : PokrovHealthStateDegraded;
        } else {
            state = PokrovHealthStateStopped;
        }

        dispatch_async(dispatch_get_main_queue(), ^{
            PokrovMenuBarController *strongSelf = weakSelf;
            if (!strongSelf) {
                return;
            }
            strongSelf.requestInFlight = NO;
            [strongSelf applyState:state];
        });
    }];
    [task resume];
}

- (void)openHealth:(id)sender {
    (void)sender;
    if (!self.healthURL) {
        [self showErrorWithMessage:@"Invalid health URL"
                            detail:[NSString stringWithFormat:
                                    @"%@\n\nPass --url http://127.0.0.1:18080/health when starting the menu bar helper.",
                                    self.healthURLText]];
        return;
    }
    if (![[NSWorkspace sharedWorkspace] openURL:self.healthURL]) {
        [self showErrorWithMessage:@"Could not open health URL"
                            detail:self.healthURL.absoluteString];
    }
}

- (void)startService:(id)sender {
    (void)sender;
    [self performServiceAction:PokrovServiceActionStart];
}

- (void)stopService:(id)sender {
    (void)sender;
    [self performServiceAction:PokrovServiceActionStop];
}

- (void)restartService:(id)sender {
    (void)sender;
    [self performServiceAction:PokrovServiceActionRestart];
}

- (void)showLogs:(id)sender {
    (void)sender;
    NSString *logsPath = [NSHomeDirectory() stringByAppendingPathComponent:@"Library/Logs/Pokrov"];
    NSFileManager *fileManager = [NSFileManager defaultManager];
    if (![fileManager fileExistsAtPath:logsPath]) {
        [fileManager createDirectoryAtPath:logsPath
               withIntermediateDirectories:YES
                                attributes:nil
                                     error:NULL];
    }

    NSURL *logsURL = [NSURL fileURLWithPath:logsPath isDirectory:YES];
    if (![[NSWorkspace sharedWorkspace] openURL:logsURL]) {
        [self showErrorWithMessage:@"Could not open logs directory" detail:logsPath];
    }
}

- (void)quitMenuBar:(id)sender {
    (void)sender;
    [NSApp terminate:nil];
}

- (void)performServiceAction:(PokrovServiceAction)action {
    NSString *target = [self serviceTarget];
    NSDictionary<NSString *, id> *printResult = [self runLaunchctl:@[@"print", target]];
    BOOL loaded = ([printResult[@"status"] integerValue] == 0);

    switch (action) {
        case PokrovServiceActionStart:
            if (loaded) {
                [self runServiceCommand:@[@"kickstart", target] actionName:@"start"];
            } else {
                [self bootstrapServiceForAction:@"start"];
            }
            break;
        case PokrovServiceActionStop:
            if (loaded) {
                [self runServiceCommand:@[@"bootout", target] actionName:@"stop"];
            } else {
                [self refresh];
            }
            break;
        case PokrovServiceActionRestart:
            if (loaded) {
                [self runServiceCommand:@[@"kickstart", @"-k", target] actionName:@"restart"];
            } else {
                [self bootstrapServiceForAction:@"restart"];
            }
            break;
    }
}

- (void)bootstrapServiceForAction:(NSString *)actionName {
    NSString *plistPath = [self servicePlistPath];
    if (![[NSFileManager defaultManager] fileExistsAtPath:plistPath]) {
        [self showErrorWithMessage:@"Pokrov service is not installed"
                            detail:[NSString stringWithFormat:
                                    @"Expected LaunchAgent:\n%@\n\nInstall it with:\nscripts/pokrov-service.sh install",
                                    plistPath]];
        [self refresh];
        return;
    }
    [self runServiceCommand:@[@"bootstrap", [self serviceDomain], plistPath]
                 actionName:actionName];
}

- (void)runServiceCommand:(NSArray<NSString *> *)arguments actionName:(NSString *)actionName {
    NSDictionary<NSString *, id> *result = [self runLaunchctl:arguments];
    NSInteger status = [result[@"status"] integerValue];
    if (status != 0) {
        NSString *output = result[@"output"];
        if (output.length == 0) {
            output = [NSString stringWithFormat:@"launchctl exited with status %ld.", (long)status];
        }
        [self showErrorWithMessage:[NSString stringWithFormat:@"Could not %@ Pokrov service", actionName]
                            detail:output];
    }
    [self refresh];
}

- (NSDictionary<NSString *, id> *)runLaunchctl:(NSArray<NSString *> *)arguments {
    NSTask *task = [[NSTask alloc] init];
    task.executableURL = [NSURL fileURLWithPath:@"/bin/launchctl"];
    task.arguments = arguments;

    NSPipe *pipe = [NSPipe pipe];
    task.standardOutput = pipe;
    task.standardError = pipe;

    NSError *error = nil;
    if (![task launchAndReturnError:&error]) {
        return @{@"status": @(-1), @"output": error.localizedDescription ?: @""};
    }

    NSData *data = [pipe.fileHandleForReading readDataToEndOfFile];
    [task waitUntilExit];
    NSString *output = [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding] ?: @"";
    output = [output stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
    return @{@"status": @((NSInteger)task.terminationStatus), @"output": output};
}

- (NSString *)serviceDomain {
    return [NSString stringWithFormat:@"gui/%lu", (unsigned long)getuid()];
}

- (NSString *)serviceTarget {
    return [NSString stringWithFormat:@"%@/%@", [self serviceDomain], PokrovServiceLabel];
}

- (NSString *)servicePlistPath {
    NSString *relativePath = [NSString stringWithFormat:@"Library/LaunchAgents/%@.plist", PokrovServiceLabel];
    return [NSHomeDirectory() stringByAppendingPathComponent:relativePath];
}

- (void)showErrorWithMessage:(NSString *)message detail:(NSString *)detail {
    [NSApp activate];
    NSAlert *alert = [[NSAlert alloc] init];
    alert.messageText = message;
    alert.informativeText = detail ?: @"";
    alert.alertStyle = NSAlertStyleWarning;
    [alert addButtonWithTitle:@"OK"];
    [alert runModal];
}

@end

static NSString *PokrovParseHealthURLText(int argc, const char *argv[]) {
    NSString *healthURLText = PokrovDefaultHealthURL;
    for (int index = 1; index < argc; index++) {
        NSString *argument = [NSString stringWithUTF8String:argv[index]];
        if (!argument) {
            continue;
        }
        if ([argument isEqualToString:@"--url"]) {
            if (index + 1 < argc) {
                NSString *value = [NSString stringWithUTF8String:argv[++index]];
                if (value) {
                    healthURLText = value;
                } else {
                    fprintf(stderr, "PokrovMenuBar: invalid UTF-8 in --url value; using %s\n",
                            PokrovDefaultHealthURL.UTF8String);
                    healthURLText = PokrovDefaultHealthURL;
                }
            } else {
                fprintf(stderr, "PokrovMenuBar: --url requires a value; using %s\n",
                        PokrovDefaultHealthURL.UTF8String);
            }
        } else if ([argument hasPrefix:@"--url="]) {
            healthURLText = [argument substringFromIndex:[@"--url=" length]];
        }
    }
    return healthURLText;
}

static PokrovMenuBarController *gMenuBarController = nil;

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        NSString *healthURLText = PokrovParseHealthURLText(argc, argv);
        [NSApplication sharedApplication];

        gMenuBarController = [[PokrovMenuBarController alloc] initWithHealthURLText:healthURLText];
        NSApp.delegate = gMenuBarController;
        (void)[NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];

        [NSApp run];
    }
    return 0;
}
