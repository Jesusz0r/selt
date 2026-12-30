// Native macOS bridge for `selt-desktop-engine` using 100% public Apple SDK APIs:
// - ApplicationServices (`AXUIElementCopyMultipleAttributeValues`, `AXMenuBar`, `AXPress`)
// - ScreenCaptureKit (`SCContentFilter(desktopIndependentWindow:)`, `SCScreenshotManager`)
// - Vision (`VNRecognizeTextRequest` on Apple Neural Engine over dirty TileGrid crops)
// - CoreGraphics + Carbon (`CGWindowListCopyWindowInfo`, `CGEventPostToPid`, `IsSecureEventInputEnabled`)

#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Carbon/Carbon.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <IOKit/IOKitLib.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <Vision/Vision.h>
#include <libproc.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

static char *copy_json_cstr(id obj) {
    if (!obj) return NULL;
    NSError *err = nil;
    NSData *data = [NSJSONSerialization dataWithJSONObject:obj options:0 error:&err];
    if (!data || err) return NULL;
    char *out = (char *)malloc(data.length + 1);
    if (!out) return NULL;
    memcpy(out, data.bytes, data.length);
    out[data.length] = '\0';
    return out;
}

static char *copy_nsstring_cstr(NSString *s) {
    if (!s) return NULL;
    const char *utf8 = [s UTF8String];
    if (!utf8) return NULL;
    return strdup(utf8);
}

void selt_mac_free(void *ptr) {
    if (ptr) free(ptr);
}

void selt_mac_init_background_process(void) {
    @autoreleasepool {
        // Keep the out-of-process desktop sidecar invisible in the Dock and Cmd+Tab when
        // AppKit / ScreenCaptureKit initializes, while staying inside Selt.app for TCC.
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyProhibited];
    }
}

int selt_mac_is_ax_trusted(void) {
    return AXIsProcessTrusted() ? 1 : 0;
}

int selt_mac_is_secure_input_enabled(void) {
    return IsSecureEventInputEnabled() ? 1 : 0;
}

char *selt_mac_secure_input_holder(void) {
    @autoreleasepool {
        io_registry_entry_t root = IORegistryGetRootEntry(MACH_PORT_NULL);
        if (!root) return NULL;
        CFTypeRef usersRef = IORegistryEntryCreateCFProperty(
            root,
            CFSTR("IOConsoleUsers"),
            kCFAllocatorDefault,
            0
        );
        IOObjectRelease(root);
        if (!usersRef) return NULL;
        id usersObj = (__bridge_transfer id)usersRef;
        if (![usersObj isKindOfClass:[NSArray class]]) return NULL;

        for (id entry in (NSArray *)usersObj) {
            if (![entry isKindOfClass:[NSDictionary class]]) continue;
            NSNumber *pidNum = ((NSDictionary *)entry)[@"kCGSSessionSecureInputPID"];
            if (![pidNum isKindOfClass:[NSNumber class]] || pidNum.intValue <= 0) continue;
            pid_t holderPid = (pid_t)pidNum.intValue;
            NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:holderPid];
            if (app) {
                NSString *name = app.localizedName ?: @"unknown";
                NSString *bid = app.bundleIdentifier;
                NSString *desc = (bid && bid.length > 0)
                    ? [NSString stringWithFormat:@"%@ (%@, pid %d)", name, bid, (int)holderPid]
                    : [NSString stringWithFormat:@"%@ (pid %d)", name, (int)holderPid];
                return copy_nsstring_cstr(desc);
            }
            char nameBuf[256] = {0};
            if (proc_name(holderPid, nameBuf, (uint32_t)sizeof(nameBuf)) > 0 && nameBuf[0] != '\0') {
                NSString *desc = [NSString stringWithFormat:@"%s (pid %d)", nameBuf, (int)holderPid];
                return copy_nsstring_cstr(desc);
            }
            return copy_nsstring_cstr([NSString stringWithFormat:@"pid %d", (int)holderPid]);
        }
        return NULL;
    }
}

int selt_mac_launch_or_activate_app(const char *app_name, const char *bundle_id) {
    @autoreleasepool {
        NSString *bid = (bundle_id && bundle_id[0] != '\0') ? [NSString stringWithUTF8String:bundle_id] : nil;
        NSString *name = (app_name && app_name[0] != '\0') ? [NSString stringWithUTF8String:app_name] : nil;
        if (!bid && !name) return 0;

        NSRunningApplication *running = nil;
        if (bid) {
            NSArray<NSRunningApplication *> *matches = [NSRunningApplication runningApplicationsWithBundleIdentifier:bid];
            running = matches.firstObject;
        }
        if (!running && name) {
            for (NSRunningApplication *cand in [[NSWorkspace sharedWorkspace] runningApplications]) {
                if (cand.localizedName && [cand.localizedName caseInsensitiveCompare:name] == NSOrderedSame) {
                    running = cand;
                    break;
                }
            }
        }
        if (running && !running.isTerminated) {
            [running unhide];
            [running activateWithOptions:NSApplicationActivateAllWindows | NSApplicationActivateIgnoringOtherApps];
            return 1;
        }

        NSURL *appUrl = nil;
        if (bid) {
            appUrl = [[NSWorkspace sharedWorkspace] URLForApplicationWithBundleIdentifier:bid];
        }
        if (!appUrl && name) {
            NSString *appPath = [[NSWorkspace sharedWorkspace] fullPathForApplication:name];
            if (appPath && appPath.length > 0) {
                appUrl = [NSURL fileURLWithPath:appPath];
            }
        }
        if (!appUrl) return 0;

        NSWorkspaceOpenConfiguration *cfg = [NSWorkspaceOpenConfiguration configuration];
        cfg.activates = YES;
        __block BOOL opened = NO;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [[NSWorkspace sharedWorkspace] openApplicationAtURL:appUrl
                                              configuration:cfg
                                          completionHandler:^(NSRunningApplication *app, NSError *err) {
            if (app && !err) opened = YES;
            dispatch_semaphore_signal(sem);
        }];
        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC)));
        return opened ? 1 : 0;
    }
}

char *selt_mac_frontmost_bundle_id(void) {
    @autoreleasepool {
        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
        return copy_nsstring_cstr(front.bundleIdentifier);
    }
}

static CGFloat backing_scale_for_quartz_rect(CGRect quartzRect) {
    NSArray<NSScreen *> *screens = [NSScreen screens];
    CGFloat primaryH = screens.firstObject ? screens.firstObject.frame.size.height : 0.0;
    CGFloat bestScale = [NSScreen mainScreen] ? [NSScreen mainScreen].backingScaleFactor : 2.0;
    double bestArea = 0.0;
    for (NSScreen *scr in screens) {
        NSRect sf = scr.frame;
        CGRect qf = CGRectMake(
            sf.origin.x,
            primaryH - (sf.origin.y + sf.size.height),
            sf.size.width,
            sf.size.height
        );
        CGRect inter = CGRectIntersection(quartzRect, qf);
        if (!CGRectIsNull(inter)) {
            double area = inter.size.width * inter.size.height;
            if (area > bestArea) {
                bestArea = area;
                bestScale = scr.backingScaleFactor;
            }
        }
    }
    if (bestScale < 1.0) bestScale = 1.0;
    if (bestScale > 3.0) bestScale = 3.0;
    return bestScale;
}

static BOOL point_is_on_active_display(CGPoint pt) {
    CGDirectDisplayID disp = 0;
    uint32_t count = 0;
    CGError err = CGGetDisplaysWithPoint(pt, 1, &disp, &count);
    return (err == kCGErrorSuccess && count > 0);
}

// Thread-safe CoreGraphics check for whether `bottomY` sits flush with the bottom of the
// display containing `rect` (used to distinguish fullscreen/maximized windows from floating
// windows when deriving screen-space capture origin on a background SCK queue).
static BOOL rect_bottom_is_flush_with_display(CGRect rect) {
    CGDirectDisplayID disp = 0;
    uint32_t count = 0;
    CGPoint center = CGPointMake(CGRectGetMidX(rect), CGRectGetMidY(rect));
    if (CGGetDisplaysWithPoint(center, 1, &disp, &count) != kCGErrorSuccess || count == 0) {
        return NO;
    }
    CGRect dispBounds = CGDisplayBounds(disp);
    return fabs(CGRectGetMaxY(rect) - CGRectGetMaxY(dispBounds)) <= 8.0;
}

static BOOL query_window_rect(int32_t pid, uint32_t window_id, CGRect *outRect, BOOL *outOnScreen) {
    if (window_id != 0) {
        CFArrayRef list = CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, window_id);
        if (!list) return NO;
        NSArray *wins = (__bridge_transfer NSArray *)list;
        NSDictionary *info = wins.firstObject;
        if (![info isKindOfClass:[NSDictionary class]]) return NO;
        CGRect b = CGRectZero;
        CFDictionaryRef bdict = (__bridge CFDictionaryRef)info[(id)kCGWindowBounds];
        if (bdict) CGRectMakeWithDictionaryRepresentation(bdict, &b);
        if (outRect) *outRect = b;
        if (outOnScreen) *outOnScreen = [info[(id)kCGWindowIsOnscreen] boolValue];
        return YES;
    }
    if (pid <= 0) return NO;
    CFArrayRef list = CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        kCGNullWindowID
    );
    if (!list) return NO;
    NSArray *wins = (__bridge_transfer NSArray *)list;
    BOOL found = NO;
    double bestArea = 0.0;
    CGRect bestRect = CGRectZero;
    for (NSDictionary *info in wins) {
        NSNumber *ownerPid = info[(id)kCGWindowOwnerPID];
        if (!ownerPid || ownerPid.intValue != pid) continue;
        NSNumber *layer = info[(id)kCGWindowLayer];
        if (layer && layer.intValue != 0) continue;
        CGRect b = CGRectZero;
        CFDictionaryRef bdict = (__bridge CFDictionaryRef)info[(id)kCGWindowBounds];
        if (bdict) CGRectMakeWithDictionaryRepresentation(bdict, &b);
        if (b.size.width < 120.0 || b.size.height < 120.0) continue;
        double area = b.size.width * b.size.height;
        if (area > bestArea) {
            bestArea = area;
            bestRect = b;
            found = YES;
        }
    }
    if (found) {
        if (outRect) *outRect = bestRect;
        if (outOnScreen) *outOnScreen = YES;
    }
    return found;
}

// Waits for a window to become on-screen and stop moving (e.g. macOS Space-slide animation).
// Same-Space switches finish in ~25ms; cross-Space slides settle cleanly in ~400-500ms.
void selt_mac_wait_window_settled(int32_t pid, uint32_t window_id) {
    @autoreleasepool {
        BOOL havePrev = NO;
        CGRect prevRect = CGRectZero;
        for (int i = 0; i < 24; i++) {
            CGRect cur = CGRectZero;
            BOOL onScreen = NO;
            if (query_window_rect(pid, window_id, &cur, &onScreen) && onScreen
                && cur.size.width >= 40.0 && cur.size.height >= 40.0) {
                CGPoint center = CGPointMake(
                    cur.origin.x + cur.size.width * 0.5,
                    cur.origin.y + cur.size.height * 0.5
                );
                if (point_is_on_active_display(center)) {
                    if (havePrev
                        && fabs(cur.origin.x - prevRect.origin.x) <= 1.0
                        && fabs(cur.origin.y - prevRect.origin.y) <= 1.0) {
                        return;
                    }
                    prevRect = cur;
                    havePrev = YES;
                } else {
                    havePrev = NO;
                }
            } else {
                havePrev = NO;
            }
            usleep(25000);
        }
    }
}

char *selt_mac_list_windows_json(void) {
    @autoreleasepool {
        // Use OptionAll so windows on inactive macOS Spaces remain discoverable and attachable.
        CFArrayRef list = CGWindowListCopyWindowInfo(
            kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID
        );
        if (!list) return copy_json_cstr(@[]);
        NSArray *windows = (__bridge_transfer NSArray *)list;
        NSMutableArray *out = [NSMutableArray arrayWithCapacity:windows.count];
        NSMutableDictionary<NSNumber *, NSRunningApplication *> *appCache = [NSMutableDictionary dictionary];

        for (NSDictionary *info in windows) {
            NSNumber *layer = info[(id)kCGWindowLayer];
            if (layer && layer.intValue != 0) continue;
            NSNumber *alphaNum = info[(id)kCGWindowAlpha];
            if (alphaNum && alphaNum.doubleValue <= 0.01) continue;
            NSNumber *wid = info[(id)kCGWindowNumber];
            NSNumber *pidNum = info[(id)kCGWindowOwnerPID];
            if (!wid || !pidNum) continue;

            CGRect bounds = CGRectZero;
            CFDictionaryRef bdict = (__bridge CFDictionaryRef)info[(id)kCGWindowBounds];
            if (bdict) CGRectMakeWithDictionaryRepresentation(bdict, &bounds);
            if (bounds.size.width < 40 || bounds.size.height < 40) continue;

            NSRunningApplication *app = appCache[pidNum];
            if (!app) {
                app = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pidNum.intValue];
                if (app) appCache[pidNum] = app;
            }
            BOOL onScreen = [info[(id)kCGWindowIsOnscreen] boolValue];
            // Skip off-screen background/accessory daemons while preserving regular GUI apps across all Spaces.
            if (!onScreen && (!app || app.activationPolicy != NSApplicationActivationPolicyRegular)) {
                continue;
            }
            NSString *bundleId = app.bundleIdentifier ?: @"";
            if (!onScreen && bundleId.length == 0) continue;
            NSString *appName = info[(id)kCGWindowOwnerName] ?: (app.localizedName ?: @"");
            NSString *title = info[(id)kCGWindowName] ?: @"";
            BOOL isMinimized = (app && app.isHidden && !onScreen);
            CGFloat winScale = backing_scale_for_quartz_rect(bounds);

            [out addObject:@{
                @"windowId": wid,
                @"pid": pidNum,
                @"bundleId": bundleId,
                @"appName": appName,
                @"title": title,
                @"bounds": @{
                    @"x": @((int)llround(bounds.origin.x)),
                    @"y": @((int)llround(bounds.origin.y)),
                    @"width": @((uint32_t)llround(fmax(0.0, bounds.size.width))),
                    @"height": @((uint32_t)llround(fmax(0.0, bounds.size.height))),
                },
                @"scaleFactor": @(winScale),
                @"isOnScreen": onScreen ? @YES : @NO,
                @"isMinimized": isMinimized ? @YES : @NO,
            }];
        }
        return copy_json_cstr(out);
    }
}

// -----------------------------------------------------------------------------
// Breakthrough #1: AXMenuBar -> MenuGraph Extractor + Plane-0 Direct AXPress
// -----------------------------------------------------------------------------

static NSString *format_menu_shortcut(NSString *cmdChar, NSNumber *modsNum) {
    if (!cmdChar || cmdChar.length == 0) return nil;
    uint32_t m = modsNum ? modsNum.unsignedIntValue : 0;
    NSMutableArray<NSString *> *parts = [NSMutableArray array];
    // macOS AXMenuItemCmdModifiers bit flags:
    // bit 0 = Shift, bit 1 = Option/Alt, bit 2 = Control, bit 3 = No Command.
    if ((m & (1u << 2)) != 0) [parts addObject:@"Ctrl"];
    if ((m & (1u << 1)) != 0) [parts addObject:@"Alt"];
    if ((m & (1u << 0)) != 0) [parts addObject:@"Shift"];
    if ((m & (1u << 3)) == 0) [parts addObject:@"Cmd"];
    [parts addObject:cmdChar.uppercaseString];
    return [parts componentsJoinedByString:@"+"];
}

static void walk_menu_container(
    AXUIElementRef container,
    NSArray<NSString *> *prefixPath,
    NSArray<NSNumber *> *indexPath,
    int depth,
    NSMutableArray *outCommands
) {
    if (depth > 4 || outCommands.count >= 256) return;
    CFTypeRef childrenRef = NULL;
    if (AXUIElementCopyAttributeValue(container, kAXChildrenAttribute, &childrenRef) != kAXErrorSuccess || !childrenRef) {
        return;
    }
    NSArray *children = (__bridge_transfer NSArray *)childrenRef;
    CFArrayRef attrNames = (__bridge CFArrayRef)@[
        (__bridge NSString *)kAXTitleAttribute,
        (__bridge NSString *)kAXEnabledAttribute,
        (__bridge NSString *)kAXMenuItemMarkCharAttribute,
        (__bridge NSString *)kAXMenuItemCmdCharAttribute,
        (__bridge NSString *)kAXMenuItemCmdModifiersAttribute,
        (__bridge NSString *)kAXChildrenAttribute,
    ];

    for (NSUInteger i = 0; i < children.count && outCommands.count < 256; i++) {
        if (depth == 0 && i == 0) continue; // Skip Apple system menu.
        AXUIElementRef item = (__bridge AXUIElementRef)children[i];
        CFArrayRef valuesRef = NULL;
        if (AXUIElementCopyMultipleAttributeValues(item, attrNames, 0, &valuesRef) != kAXErrorSuccess || !valuesRef) {
            continue;
        }
        NSArray *vals = (__bridge_transfer NSArray *)valuesRef;
        NSString *title = (vals.count > 0 && [vals[0] isKindOfClass:[NSString class]]) ? vals[0] : @"";
        title = [title stringByTrimmingCharactersInSet:[NSCharacterSet whitespaceAndNewlineCharacterSet]];
        if (title.length == 0) continue;

        BOOL enabled = (vals.count > 1 && [vals[1] isKindOfClass:[NSNumber class]]) ? [vals[1] boolValue] : YES;
        NSString *mark = (vals.count > 2 && [vals[2] isKindOfClass:[NSString class]]) ? vals[2] : nil;
        NSString *cmdChar = (vals.count > 3 && [vals[3] isKindOfClass:[NSString class]]) ? vals[3] : nil;
        NSNumber *cmdMods = (vals.count > 4 && [vals[4] isKindOfClass:[NSNumber class]]) ? vals[4] : nil;
        NSArray *subChildren = (vals.count > 5 && [vals[5] isKindOfClass:[NSArray class]]) ? vals[5] : nil;

        NSArray<NSString *> *nextPath = [prefixPath arrayByAddingObject:title];
        NSArray<NSNumber *> *nextIdx = [indexPath arrayByAddingObject:@((uint16_t)i)];

        if (subChildren.count > 0) {
            // Submenu wrapper (`AXMenu`) is the first child of an `AXMenuBarItem` / parent `AXMenuItem`.
            AXUIElementRef subMenu = (__bridge AXUIElementRef)subChildren[0];
            walk_menu_container(subMenu, nextPath, nextIdx, depth + 1, outCommands);
        } else {
            NSMutableDictionary *entry = [NSMutableDictionary dictionaryWithDictionary:@{
                @"path": nextPath,
                @"title": title,
                @"enabled": enabled ? @YES : @NO,
                @"checked": (mark != nil && mark.length > 0) ? @YES : @NO,
                @"axIndexPath": nextIdx,
            }];
            NSString *sc = format_menu_shortcut(cmdChar, cmdMods);
            if (sc) entry[@"shortcut"] = sc;
            [outCommands addObject:entry];
        }
    }
}

char *selt_mac_extract_menu_graph_json(int32_t pid, const char *bundle_id) {
    @autoreleasepool {
        AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
        if (!app) return NULL;
        CFTypeRef menuBarRef = NULL;
        AXError err = AXUIElementCopyAttributeValue(app, kAXMenuBarAttribute, &menuBarRef);
        CFRelease(app);
        if (err != kAXErrorSuccess || !menuBarRef) {
            return copy_json_cstr(@{
                @"appScope": bundle_id ? [NSString stringWithUTF8String:bundle_id] : @"",
                @"commands": @[],
            });
        }
        AXUIElementRef menuBar = (AXUIElementRef)menuBarRef;
        NSMutableArray *commands = [NSMutableArray array];
        walk_menu_container(menuBar, @[], @[], 0, commands);
        CFRelease(menuBar);
        return copy_json_cstr(@{
            @"appScope": bundle_id ? [NSString stringWithUTF8String:bundle_id] : @"",
            @"commands": commands,
        });
    }
}

int selt_mac_invoke_menu_command(int32_t pid, const uint16_t *indices, size_t len) {
    @autoreleasepool {
        if (!indices || len == 0) return 0;
        AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
        if (!app) return 0;
        CFTypeRef menuBarRef = NULL;
        if (AXUIElementCopyAttributeValue(app, kAXMenuBarAttribute, &menuBarRef) != kAXErrorSuccess || !menuBarRef) {
            CFRelease(app);
            return 0;
        }
        CFRelease(app);
        AXUIElementRef curContainer = (AXUIElementRef)menuBarRef;
        AXUIElementRef targetItem = NULL;

        for (size_t step = 0; step < len; step++) {
            CFTypeRef childrenRef = NULL;
            if (AXUIElementCopyAttributeValue(curContainer, kAXChildrenAttribute, &childrenRef) != kAXErrorSuccess || !childrenRef) {
                CFRelease(curContainer);
                return 0;
            }
            NSArray *children = (__bridge_transfer NSArray *)childrenRef;
            uint16_t idx = indices[step];
            if (idx >= children.count) {
                CFRelease(curContainer);
                return 0;
            }
            AXUIElementRef item = (__bridge AXUIElementRef)children[idx];
            if (step + 1 == len) {
                targetItem = (AXUIElementRef)CFRetain(item);
                CFRelease(curContainer);
                break;
            }
            // Descend into item's submenu (`AXMenu` child 0).
            CFTypeRef subRef = NULL;
            if (AXUIElementCopyAttributeValue(item, kAXChildrenAttribute, &subRef) != kAXErrorSuccess || !subRef) {
                CFRelease(curContainer);
                return 0;
            }
            NSArray *subs = (__bridge_transfer NSArray *)subRef;
            if (subs.count == 0) {
                CFRelease(curContainer);
                return 0;
            }
            AXUIElementRef nextContainer = (AXUIElementRef)CFRetain((__bridge AXUIElementRef)subs[0]);
            CFRelease(curContainer);
            curContainer = nextContainer;
        }

        if (!targetItem) return 0;
        AXError pressErr = AXUIElementPerformAction(targetItem, kAXPressAction);
        CFRelease(targetItem);
        return pressErr == kAXErrorSuccess ? 1 : 0;
    }
}

// -----------------------------------------------------------------------------
// Breakthrough #2 (AX Fast-Path): Batched `AXUIElementCopyMultipleAttributeValues`
// -----------------------------------------------------------------------------

static NSString *canonical_ax_role(NSString *axRole, NSString *subrole) {
    if ([subrole isEqualToString:@"AXSecureTextField"]) return @"textbox";
    if ([axRole isEqualToString:@"AXButton"]) return @"button";
    if ([axRole isEqualToString:@"AXCheckBox"]) return @"checkbox";
    if ([axRole isEqualToString:@"AXRadioButton"]) return @"radio";
    if ([axRole isEqualToString:@"AXTextField"] || [axRole isEqualToString:@"AXTextArea"]
        || [axRole isEqualToString:@"AXComboBox"] || [axRole isEqualToString:@"AXSearchField"]) {
        return @"textbox";
    }
    if ([axRole isEqualToString:@"AXPopUpButton"] || [axRole isEqualToString:@"AXMenuButton"]) return @"combobox";
    if ([axRole isEqualToString:@"AXLink"]) return @"link";
    if ([axRole isEqualToString:@"AXSlider"]) return @"slider";
    if ([axRole isEqualToString:@"AXTabGroup"] || [axRole isEqualToString:@"AXTab"]) return @"tab";
    if ([axRole isEqualToString:@"AXMenuItem"]) return @"menuitem";
    if ([axRole isEqualToString:@"AXStaticText"]) return @"statictext";
    return axRole.lowercaseString ?: @"unknown";
}

static BOOL is_interactive_ax_role(NSString *axRole) {
    static NSSet<NSString *> *roles = nil;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        roles = [NSSet setWithArray:@[
            @"AXButton", @"AXCheckBox", @"AXRadioButton", @"AXTextField", @"AXTextArea",
            @"AXSearchField", @"AXComboBox", @"AXPopUpButton", @"AXMenuButton", @"AXLink",
            @"AXSlider", @"AXMenuItem", @"AXDisclosureTriangle", @"AXIncrementor", @"AXTab",
            @"AXSegmentedControl", @"AXSwitch", @"AXColorWell", @"AXRow", @"AXCell"
        ]];
    });
    return [roles containsObject:axRole];
}

static BOOL is_priority_ax_container_role(NSString *axRole) {
    return [axRole isEqualToString:@"AXWebArea"]
        || [axRole isEqualToString:@"AXScrollArea"]
        || [axRole isEqualToString:@"AXSheet"]
        || [axRole isEqualToString:@"AXDialog"]
        || [axRole isEqualToString:@"AXSplitGroup"];
}

static BOOL extract_ax_point(id val, CGPoint *outPt) {
    if (!val || CFGetTypeID((__bridge CFTypeRef)val) != AXValueGetTypeID()) return NO;
    return AXValueGetValue((__bridge AXValueRef)val, kAXValueTypeCGPoint, outPt);
}

static BOOL extract_ax_size(id val, CGSize *outSz) {
    if (!val || CFGetTypeID((__bridge CFTypeRef)val) != AXValueGetTypeID()) return NO;
    return AXValueGetValue((__bridge AXValueRef)val, kAXValueTypeCGSize, outSz);
}

static AXUIElementRef find_target_ax_window(AXUIElementRef app, CGRect targetBounds, NSUInteger *outWinIdx) {
    *outWinIdx = 0;
    CFTypeRef winsRef = NULL;
    if (AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &winsRef) == kAXErrorSuccess && winsRef) {
        NSArray *wins = (__bridge_transfer NSArray *)winsRef;
        AXUIElementRef best = NULL;
        double bestDist = 1e18;
        for (NSUInteger i = 0; i < wins.count; i++) {
            AXUIElementRef w = (__bridge AXUIElementRef)wins[i];
            CFTypeRef posRef = NULL, szRef = NULL;
            CGPoint pt = CGPointZero;
            CGSize sz = CGSizeZero;
            BOOL okP = (AXUIElementCopyAttributeValue(w, kAXPositionAttribute, &posRef) == kAXErrorSuccess && posRef && extract_ax_point((__bridge_transfer id)posRef, &pt));
            BOOL okS = (AXUIElementCopyAttributeValue(w, kAXSizeAttribute, &szRef) == kAXErrorSuccess && szRef && extract_ax_size((__bridge_transfer id)szRef, &sz));
            if (okP && okS) {
                double d = fabs(pt.x - targetBounds.origin.x) + fabs(pt.y - targetBounds.origin.y)
                         + fabs(sz.width - targetBounds.size.width) + fabs(sz.height - targetBounds.size.height);
                if (d < bestDist) {
                    bestDist = d;
                    if (best) CFRelease(best);
                    best = (AXUIElementRef)CFRetain(w);
                    *outWinIdx = i;
                }
            }
        }
        if (best) return best;
        if (wins.count > 0) return (AXUIElementRef)CFRetain((__bridge AXUIElementRef)wins[0]);
    }
    CFTypeRef focused = NULL;
    if (AXUIElementCopyAttributeValue(app, kAXFocusedWindowAttribute, &focused) == kAXErrorSuccess && focused) {
        return (AXUIElementRef)focused;
    }
    return NULL;
}

static NSMutableArray *scan_ax_window_once(
    AXUIElementRef win,
    NSUInteger winIdx,
    CGRect winBounds,
    uint32_t win_w,
    uint32_t win_h,
    int interactive_only,
    uint64_t budgetNs,
    BOOL *outHasSheet
) {
    BOOL hasSheet = NO;
    CFTypeRef sheetsRef = NULL;
    if (AXUIElementCopyAttributeValue(win, CFSTR("AXSheets"), &sheetsRef) == kAXErrorSuccess && sheetsRef) {
        NSArray *sheets = (__bridge_transfer NSArray *)sheetsRef;
        hasSheet = sheets.count > 0;
    }
    if (outHasSheet) *outHasSheet = hasSheet;

    CFArrayRef attrNames = (__bridge CFArrayRef)@[
        (__bridge NSString *)kAXRoleAttribute,
        (__bridge NSString *)kAXSubroleAttribute,
        (__bridge NSString *)kAXTitleAttribute,
        (__bridge NSString *)kAXDescriptionAttribute,
        (__bridge NSString *)kAXValueAttribute,
        (__bridge NSString *)kAXEnabledAttribute,
        (__bridge NSString *)kAXPositionAttribute,
        (__bridge NSString *)kAXSizeAttribute,
        (__bridge NSString *)kAXChildrenAttribute,
        (__bridge NSString *)kAXHelpAttribute,
    ];

    NSMutableArray *outNodes = [NSMutableArray array];
    // Two-tier worklist: priority containers (AXWebArea / AXScrollArea / AXSheet / AXDialog)
    // and their entire subtrees are drained ahead of browser tab strips so 25+ tabs never starve
    // page DOM controls. Tuple: [AXUIElementRef, pathString, depth, ancestorLabel, inPriority]
    NSMutableArray *priorityQueue = [NSMutableArray array];
    NSMutableArray *normalQueue = [NSMutableArray array];
    [priorityQueue addObject:@[(__bridge id)win, [NSString stringWithFormat:@"%lu", (unsigned long)winIdx], @0, @"", @NO]];

    uint64_t startNs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    NSUInteger pHead = 0;
    NSUInteger nHead = 0;
    NSUInteger refCounter = 1;

    while ((pHead < priorityQueue.count || nHead < normalQueue.count) && outNodes.count < 250) {
        if ((clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - startNs) >= budgetNs) break;
        NSArray *item = (pHead < priorityQueue.count)
            ? priorityQueue[pHead++]
            : normalQueue[nHead++];
        AXUIElementRef el = (__bridge AXUIElementRef)item[0];
        NSString *pathStr = item[1];
        int depth = [item[2] intValue];
        NSString *anc = item[3];
        BOOL inPriority = [item[4] boolValue];
        if (depth > 28) continue;

        NSString *role = @"";
        NSString *subrole = @"";
        NSString *title = @"";
        NSString *desc = @"";
        NSString *help = @"";
        id rawVal = nil;
        BOOL enabled = YES;
        CGPoint pt = CGPointZero;
        CGSize sz = CGSizeZero;
        BOOL hasPos = NO;
        BOOL hasSz = NO;
        NSArray *children = nil;

        CFArrayRef valuesRef = NULL;
        if (AXUIElementCopyMultipleAttributeValues(el, attrNames, 0, &valuesRef) == kAXErrorSuccess && valuesRef) {
            NSArray *vals = (__bridge_transfer NSArray *)valuesRef;
            role = (vals.count > 0 && [vals[0] isKindOfClass:[NSString class]]) ? vals[0] : @"";
            subrole = (vals.count > 1 && [vals[1] isKindOfClass:[NSString class]]) ? vals[1] : @"";
            title = (vals.count > 2 && [vals[2] isKindOfClass:[NSString class]]) ? vals[2] : @"";
            desc = (vals.count > 3 && [vals[3] isKindOfClass:[NSString class]]) ? vals[3] : @"";
            rawVal = (vals.count > 4) ? vals[4] : nil;
            enabled = (vals.count > 5 && [vals[5] isKindOfClass:[NSNumber class]]) ? [vals[5] boolValue] : YES;
            hasPos = (vals.count > 6) && extract_ax_point(vals[6], &pt);
            hasSz = (vals.count > 7) && extract_ax_size(vals[7], &sz);
            children = (vals.count > 8 && [vals[8] isKindOfClass:[NSArray class]]) ? vals[8] : nil;
            help = (vals.count > 9 && [vals[9] isKindOfClass:[NSString class]]) ? vals[9] : @"";
        } else {
            // Fallback when an app rejects batched reads on a container (e.g. Chrome AXWindow/AXWebArea):
            // read role + children individually so traversal never stops at depth 0.
            CFTypeRef roleRef = NULL;
            if (AXUIElementCopyAttributeValue(el, kAXRoleAttribute, &roleRef) == kAXErrorSuccess && roleRef) {
                id rObj = (__bridge_transfer id)roleRef;
                if ([rObj isKindOfClass:[NSString class]]) role = rObj;
            }
            CFTypeRef chRef = NULL;
            if (AXUIElementCopyAttributeValue(el, kAXChildrenAttribute, &chRef) == kAXErrorSuccess && chRef) {
                id cObj = (__bridge_transfer id)chRef;
                if ([cObj isKindOfClass:[NSArray class]]) children = cObj;
            }
            if (role.length == 0 && children.count == 0) continue;
        }

        BOOL isSecure = [subrole isEqualToString:@"AXSecureTextField"] || [role isEqualToString:@"AXSecureTextField"];
        NSString *valStr = @"";
        if (isSecure) {
            valStr = @"[redacted]";
        } else if ([rawVal isKindOfClass:[NSString class]]) {
            valStr = rawVal;
            if (valStr.length > 160) {
                NSRange r = [valStr rangeOfComposedCharacterSequenceAtIndex:160];
                valStr = [valStr substringToIndex:r.location];
            }
        } else if ([rawVal isKindOfClass:[NSNumber class]]) {
            valStr = [rawVal stringValue];
        }

        NSString *name = title.length > 0
            ? title
            : (desc.length > 0
                ? desc
                : (help.length > 0 ? help : ([role isEqualToString:@"AXStaticText"] ? valStr : @"")));
        BOOL interactive = is_interactive_ax_role(role);
        BOOL include = interactive || (!interactive_only && [role isEqualToString:@"AXStaticText"] && name.length > 0);

        BOOL insideViewport = YES;
        if (hasPos && hasSz && sz.width > 1 && sz.height > 1) {
            int relX = (int)llround(pt.x - winBounds.origin.x);
            int relY = (int)llround(pt.y - winBounds.origin.y);
            uint32_t rw = (uint32_t)llround(sz.width);
            uint32_t rh = (uint32_t)llround(sz.height);
            insideViewport = (relX + (int)rw > 0 && relY + (int)rh > 0 && relX < (int)win_w && relY < (int)win_h);
            if (include && insideViewport) {
                NSString *refId = [NSString stringWithFormat:@"@d%lu", (unsigned long)(refCounter++)];
                [outNodes addObject:@{
                    @"ref": refId,
                    @"role": canonical_ax_role(role, subrole),
                    @"tag": role,
                    @"name": name,
                    @"text": valStr.length > 0 ? valStr : name,
                    @"selector": [NSString stringWithFormat:@"ax:%@", pathStr],
                    @"rect": @{
                        @"x": @(relX),
                        @"y": @(relY),
                        @"width": @(rw),
                        @"height": @(rh),
                    },
                    @"interactive": interactive ? @YES : @NO,
                    @"disabled": (!enabled) ? @YES : @NO,
                    @"ancestorText": anc,
                }];
            }
        }

        // Skip walking subtrees of off-viewport containers (except root/scroll/web containers whose
        // virtual bounds can exceed or sit offset from the visible window rect).
        BOOL keepChildren = insideViewport
            || depth <= 3
            || [role isEqualToString:@"AXWindow"]
            || is_priority_ax_container_role(role)
            || [role isEqualToString:@"AXGroup"];

        NSString *nextAnc = anc;
        if (([role isEqualToString:@"AXSheet"] || [role isEqualToString:@"AXDialog"] || [role isEqualToString:@"AXGroup"] || [role isEqualToString:@"AXRow"]) && name.length > 0) {
            nextAnc = name;
        }
        if (keepChildren && children.count > 0) {
            NSUInteger limit = children.count > 120 ? 120 : children.count;
            BOOL childPriority = inPriority || is_priority_ax_container_role(role);
            for (NSUInteger ci = 0; ci < limit; ci++) {
                NSString *cpath = [NSString stringWithFormat:@"%@.%lu", pathStr, (unsigned long)ci];
                NSArray *entry = @[children[ci], cpath, @(depth + 1), nextAnc, childPriority ? @YES : @NO];
                if (childPriority) {
                    [priorityQueue addObject:entry];
                } else {
                    [normalQueue addObject:entry];
                }
            }
        }
    }

    return outNodes;
}

char *selt_mac_scan_ax_nodes_json(
    int32_t pid,
    uint32_t window_id,
    int32_t win_x,
    int32_t win_y,
    uint32_t win_w,
    uint32_t win_h,
    int interactive_only,
    uint64_t timeout_ms
) {
    (void)window_id;
    @autoreleasepool {
        AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
        if (!app) return NULL;
        // Cap individual AX IPC waits so unresponsive renderers never stall for macOS's 6s default.
        AXUIElementSetMessagingTimeout(app, 0.25f);

        static NSMutableSet<NSNumber *> *wokenPids = nil;
        static dispatch_once_t once;
        dispatch_once(&once, ^{
            wokenPids = [NSMutableSet set];
        });
        BOOL firstWake = NO;
        @synchronized(wokenPids) {
            NSNumber *pidKey = @(pid);
            if (![wokenPids containsObject:pidKey]) {
                [wokenPids addObject:pidKey];
                firstWake = YES;
            }
        }
        // Enable accessibility lazily on the attached app only:
        // - AXManualAccessibility wakes Electron apps
        // - AXEnhancedUserInterface wakes Google Chrome / Chromium / Safari AXWebArea renderers
        AXUIElementSetAttributeValue(app, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
        AXUIElementSetAttributeValue(app, CFSTR("AXEnhancedUserInterface"), kCFBooleanTrue);

        CGRect winBounds = CGRectMake(win_x, win_y, win_w, win_h);
        NSUInteger winIdx = 0;
        AXUIElementRef win = find_target_ax_window(app, winBounds, &winIdx);
        if (!win) {
            CFRelease(app);
            return copy_json_cstr(@{ @"nodes": @[], @"hasSheet": @NO });
        }

        uint64_t budgetNs = (timeout_ms > 0 ? timeout_ms : 350) * 1000000ULL;
        BOOL hasSheet = NO;
        NSMutableArray *outNodes = scan_ax_window_once(
            win, winIdx, winBounds, win_w, win_h, interactive_only, budgetNs, &hasSheet
        );

        // Chromium materializes its AXWebArea tree asynchronously right after first wake.
        // Give it one brief 120ms settle and rescan when the initial wake yields < 2 nodes.
        if (firstWake && outNodes.count < 2) {
            CFRelease(win);
            usleep(120000);
            win = find_target_ax_window(app, winBounds, &winIdx);
            if (win) {
                outNodes = scan_ax_window_once(
                    win, winIdx, winBounds, win_w, win_h, interactive_only, budgetNs, &hasSheet
                );
            }
        }

        if (win) CFRelease(win);
        CFRelease(app);
        return copy_json_cstr(@{
            @"nodes": outNodes,
            @"hasSheet": hasSheet ? @YES : @NO,
        });
    }
}

static BOOL parse_nonneg_index(NSString *part, NSUInteger *out) {
    if (part.length == 0 || part.length > 10) return NO;
    NSUInteger val = 0;
    for (NSUInteger i = 0; i < part.length; i++) {
        unichar c = [part characterAtIndex:i];
        if (c < '0' || c > '9') return NO;
        val = val * 10 + (NSUInteger)(c - '0');
    }
    *out = val;
    return YES;
}

static AXUIElementRef resolve_ax_path(int32_t pid, const char *ax_selector) {
    if (!ax_selector || strncmp(ax_selector, "ax:", 3) != 0) return NULL;
    NSString *path = [NSString stringWithUTF8String:(ax_selector + 3)];
    if (!path || path.length == 0) return NULL;
    NSArray<NSString *> *parts = [path componentsSeparatedByString:@"."];
    if (parts.count == 0) return NULL;

    NSUInteger winIdx = 0;
    if (!parse_nonneg_index(parts[0], &winIdx)) return NULL;

    AXUIElementRef app = AXUIElementCreateApplication((pid_t)pid);
    if (!app) return NULL;
    CFTypeRef winsRef = NULL;
    if (AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &winsRef) != kAXErrorSuccess || !winsRef) {
        CFRelease(app);
        return NULL;
    }
    CFRelease(app);
    NSArray *wins = (__bridge_transfer NSArray *)winsRef;
    if (winIdx >= wins.count) return NULL;

    AXUIElementRef cur = (AXUIElementRef)CFRetain((__bridge AXUIElementRef)wins[winIdx]);
    for (NSUInteger i = 1; i < parts.count; i++) {
        NSUInteger ci = 0;
        if (!parse_nonneg_index(parts[i], &ci)) {
            CFRelease(cur);
            return NULL;
        }
        CFTypeRef childrenRef = NULL;
        if (AXUIElementCopyAttributeValue(cur, kAXChildrenAttribute, &childrenRef) != kAXErrorSuccess || !childrenRef) {
            CFRelease(cur);
            return NULL;
        }
        NSArray *children = (__bridge_transfer NSArray *)childrenRef;
        if (ci >= children.count) {
            CFRelease(cur);
            return NULL;
        }
        AXUIElementRef next = (AXUIElementRef)CFRetain((__bridge AXUIElementRef)children[ci]);
        CFRelease(cur);
        cur = next;
    }
    return cur;
}

int selt_mac_ax_press(int32_t pid, const char *ax_selector) {
    @autoreleasepool {
        AXUIElementRef el = resolve_ax_path(pid, ax_selector);
        if (!el) return 0;
        AXError err = AXUIElementPerformAction(el, kAXPressAction);
        CFRelease(el);
        return err == kAXErrorSuccess ? 1 : 0;
    }
}

int selt_mac_ax_set_value(int32_t pid, const char *ax_selector, const char *value) {
    @autoreleasepool {
        AXUIElementRef el = resolve_ax_path(pid, ax_selector);
        if (!el) return 0;
        NSString *nsVal = value ? [NSString stringWithUTF8String:value] : @"";
        AXError err = AXUIElementSetAttributeValue(el, kAXValueAttribute, (__bridge CFTypeRef)nsVal);
        if (err == kAXErrorSuccess) {
            // Confirm/notify AppKit controls if supported.
            (void)AXUIElementPerformAction(el, kAXConfirmAction);
        }
        CFRelease(el);
        return err == kAXErrorSuccess ? 1 : 0;
    }
}

// -----------------------------------------------------------------------------
// ScreenCaptureKit In-Place Window Capture (macOS 14+ SCScreenshotManager)
// -----------------------------------------------------------------------------

uint8_t *selt_mac_capture_window_rgba(
    uint32_t window_id,
    uint32_t *out_w,
    uint32_t *out_h,
    int32_t *out_lx,
    int32_t *out_ly,
    uint32_t *out_lw,
    uint32_t *out_lh,
    char **out_err
) {
    @autoreleasepool {
        *out_w = 0;
        *out_h = 0;
        if (out_lx) *out_lx = 0;
        if (out_ly) *out_ly = 0;
        if (out_lw) *out_lw = 0;
        if (out_lh) *out_lh = 0;
        if (out_err) *out_err = NULL;

        if (@available(macOS 14.0, *)) {
            // Capture AppKit main-screen fallback scale on the caller thread before entering
            // ScreenCaptureKit's background completion queue.
            CGFloat mainFallbackScale = [NSScreen mainScreen] ? [NSScreen mainScreen].backingScaleFactor : 2.0;
            NSLock *lock = [[NSLock alloc] init];
            __block BOOL timedOut = NO;
            __block CGImageRef captured = NULL;
            __block NSString *errMsg = nil;
            __block CGRect capturedLogicalRect = CGRectZero;
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);

            [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                                                       onScreenWindowsOnly:NO
                                                         completionHandler:^(SCShareableContent *content, NSError *err) {
                if (err || !content) {
                    [lock lock];
                    if (!timedOut) {
                        errMsg = err ? [NSString stringWithFormat:@"SCShareableContent failed (%@ %ld): %@", err.domain, (long)err.code, err.localizedDescription]
                                     : @"SCShareableContent returned nil";
                    }
                    [lock unlock];
                    dispatch_semaphore_signal(sem);
                    return;
                }
                SCWindow *target = nil;
                for (SCWindow *w in content.windows) {
                    if (w.windowID == window_id) {
                        target = w;
                        break;
                    }
                }
                if (!target) {
                    [lock lock];
                    if (!timedOut) {
                        errMsg = [NSString stringWithFormat:@"Window %u not found in SCShareableContent", window_id];
                    }
                    [lock unlock];
                    dispatch_semaphore_signal(sem);
                    return;
                }

                SCContentFilter *filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:target];
                CGRect targetFrame = target.frame;
                CGRect contentRect = filter.contentRect;
                double captureW = (contentRect.size.width >= 1.0) ? contentRect.size.width : targetFrame.size.width;
                double captureH = (contentRect.size.height >= 1.0) ? contentRect.size.height : targetFrame.size.height;

                // Resolve exact screen-space origin of the composited capture across any display
                // size, multi-monitor offset, and macOS Immersive Fullscreen chrome stack.
                double originX = targetFrame.origin.x;
                double originY = targetFrame.origin.y;
                BOOL contentHasScreenOrigin =
                    contentRect.size.width >= 1.0 && contentRect.size.height >= 1.0
                    && contentRect.origin.x <= targetFrame.origin.x + 2.0
                    && contentRect.origin.y <= targetFrame.origin.y + 2.0
                    && CGRectGetMaxX(contentRect) >= CGRectGetMaxX(targetFrame) - 2.0
                    && CGRectGetMaxY(contentRect) >= CGRectGetMaxY(targetFrame) - 2.0
                    && (fabs(contentRect.origin.x) > 0.5 || fabs(contentRect.origin.y) > 0.5
                        || (fabs(targetFrame.origin.x) <= 2.0 && fabs(targetFrame.origin.y) <= 2.0));
                if (contentHasScreenOrigin) {
                    originX = contentRect.origin.x;
                    originY = contentRect.origin.y;
                } else {
                    double dw = captureW - targetFrame.size.width;
                    double dh = captureH - targetFrame.size.height;
                    if (fabs(dw) > 2.0) {
                        originX = targetFrame.origin.x - dw * 0.5;
                    }
                    if (dh > 2.0) {
                        // Prefer exact top of same-PID fullscreen header strips stacked directly
                        // above targetFrame; fall back to bottom-aligned screen coordinates.
                        pid_t ownerPid = target.owningApplication ? target.owningApplication.processID : 0;
                        double minTopY = targetFrame.origin.y;
                        BOOL foundStrip = NO;
                        if (ownerPid > 0) {
                            for (SCWindow *w in content.windows) {
                                if (w.windowID == target.windowID) continue;
                                if (!w.owningApplication || w.owningApplication.processID != ownerPid) continue;
                                CGRect wf = w.frame;
                                if (wf.size.height < 16.0 || wf.size.height > 220.0) continue;
                                if (fabs(wf.origin.x - targetFrame.origin.x) > 4.0) continue;
                                if (fabs(wf.size.width - targetFrame.size.width) > 4.0) continue;
                                if (wf.origin.y < targetFrame.origin.y && CGRectGetMaxY(wf) <= targetFrame.origin.y + 4.0) {
                                    if (wf.origin.y < minTopY) {
                                        minTopY = wf.origin.y;
                                        foundStrip = YES;
                                    }
                                }
                            }
                        }
                        double bottomY = CGRectGetMaxY(targetFrame);
                        if (foundStrip && fabs((bottomY - minTopY) - captureH) <= 6.0) {
                            originY = minTopY;
                        } else if (rect_bottom_is_flush_with_display(targetFrame)) {
                            originY = bottomY - captureH;
                        }
                    }
                }
                CGRect resolvedLogical = CGRectMake(originX, originY, captureW, captureH);

                // Use the target window's actual display pixel scale (handles mixed-DPI monitors)
                // without touching AppKit NSScreen on ScreenCaptureKit's background queue.
                CGFloat scale = (CGFloat)filter.pointPixelScale;
                if (scale < 0.5) {
                    scale = mainFallbackScale;
                }
                if (scale < 1.0) scale = 1.0;
                if (scale > 3.0) scale = 3.0;

                // Size the output buffer to the exact aspect ratio of `captureW x captureH` so
                // SCScreenshotManager never inserts black pillarbox/letterbox bars at any display size.
                double rawW = fmax(1.0, captureW * scale);
                double rawH = fmax(1.0, captureH * scale);
                double maxDim = fmax(rawW, rawH);
                if (maxDim > 3840.0) {
                    double ratio = 3840.0 / maxDim;
                    rawW = fmax(1.0, rawW * ratio);
                    rawH = fmax(1.0, rawH * ratio);
                }
                SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
                cfg.width = (size_t)llround(rawW);
                cfg.height = (size_t)llround(rawH);
                cfg.preservesAspectRatio = YES;
                cfg.ignoreShadowsSingleWindow = YES;
                cfg.showsCursor = NO;
                [SCScreenshotManager captureImageWithFilter:filter
                                              configuration:cfg
                                          completionHandler:^(CGImageRef image, NSError *capErr) {
                    [lock lock];
                    if (!timedOut) {
                        if (image && !capErr) {
                            captured = CGImageRetain(image);
                            capturedLogicalRect = resolvedLogical;
                        } else if (capErr) {
                            errMsg = [NSString stringWithFormat:@"SCScreenshotManager failed (%@ %ld): %@", capErr.domain, (long)capErr.code, capErr.localizedDescription];
                        } else {
                            errMsg = @"SCScreenshotManager returned empty image";
                        }
                    }
                    [lock unlock];
                    dispatch_semaphore_signal(sem);
                }];
            }];

            long waited = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(4 * NSEC_PER_SEC)));
            [lock lock];
            if (waited != 0) {
                timedOut = YES;
                if (!errMsg) errMsg = @"ScreenCaptureKit timed out after 4s";
            }
            CGImageRef img = captured;
            captured = NULL;
            CGRect logicalRect = capturedLogicalRect;
            NSString *finalErr = errMsg;
            [lock unlock];
            if (!img) {
                if (out_err && finalErr) *out_err = copy_nsstring_cstr(finalErr);
                return NULL;
            }

            size_t w = CGImageGetWidth(img);
            size_t h = CGImageGetHeight(img);
            if (w == 0 || h == 0 || w > 8192 || h > 8192) {
                CGImageRelease(img);
                if (out_err) *out_err = copy_nsstring_cstr(@"ScreenCaptureKit returned invalid frame dimensions");
                return NULL;
            }
            size_t byteCount = w * h * 4;
            uint8_t *buf = (uint8_t *)calloc(1, byteCount);
            if (!buf) {
                CGImageRelease(img);
                if (out_err) *out_err = copy_nsstring_cstr(@"Failed to allocate RGBA capture buffer");
                return NULL;
            }
            CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
            CGContextRef ctx = CGBitmapContextCreate(
                buf,
                w,
                h,
                8,
                w * 4,
                cs,
                kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
            );
            CGColorSpaceRelease(cs);
            if (!ctx) {
                free(buf);
                CGImageRelease(img);
                if (out_err) *out_err = copy_nsstring_cstr(@"Failed to create CGBitmapContext for capture");
                return NULL;
            }
            CGContextDrawImage(ctx, CGRectMake(0, 0, (CGFloat)w, (CGFloat)h), img);
            CGContextRelease(ctx);
            CGImageRelease(img);

            *out_w = (uint32_t)w;
            *out_h = (uint32_t)h;
            if (logicalRect.size.width >= 1.0 && logicalRect.size.height >= 1.0) {
                if (out_lx) *out_lx = (int32_t)llround(logicalRect.origin.x);
                if (out_ly) *out_ly = (int32_t)llround(logicalRect.origin.y);
                if (out_lw) *out_lw = (uint32_t)llround(fmax(1.0, logicalRect.size.width));
                if (out_lh) *out_lh = (uint32_t)llround(fmax(1.0, logicalRect.size.height));
            }
            return buf;
        }
        if (out_err) *out_err = copy_nsstring_cstr(@"ScreenCaptureKit requires macOS 14.0 or later");
        return NULL;
    }
}

static void selt_free_data_provider(void *info, const void *data, size_t size) {
    (void)info;
    (void)size;
    free((void *)data);
}

// -----------------------------------------------------------------------------
// Breakthrough #2 (OCR): Dirty-Tile Apple Vision ANE OCR (`VNRecognizeTextRequest`)
// -----------------------------------------------------------------------------

char *selt_mac_ocr_rgba_region_json(
    const uint8_t *rgba,
    uint32_t frame_w,
    uint32_t frame_h,
    int32_t cx,
    int32_t cy,
    uint32_t cw,
    uint32_t ch,
    uint32_t logical_w,
    uint32_t logical_h
) {
    @autoreleasepool {
        if (!rgba || frame_w == 0 || frame_h == 0 || cw == 0 || ch == 0) {
            return copy_json_cstr(@[]);
        }
        uint32_t x0 = cx < 0 ? 0 : (uint32_t)cx;
        uint32_t y0 = cy < 0 ? 0 : (uint32_t)cy;
        if (x0 >= frame_w || y0 >= frame_h) return copy_json_cstr(@[]);
        uint32_t rw = (x0 + cw > frame_w) ? (frame_w - x0) : cw;
        uint32_t rh = (y0 + ch > frame_h) ? (frame_h - y0) : ch;

        // Extract tight cropped RGBA buffer for Apple Vision.
        size_t cropRowBytes = (size_t)rw * 4;
        uint8_t *cropBuf = (uint8_t *)malloc(cropRowBytes * rh);
        if (!cropBuf) return copy_json_cstr(@[]);
        for (uint32_t row = 0; row < rh; row++) {
            const uint8_t *src = rgba + (((size_t)(y0 + row) * frame_w + x0) * 4);
            memcpy(cropBuf + ((size_t)row * cropRowBytes), src, cropRowBytes);
        }

        CGDataProviderRef provider = CGDataProviderCreateWithData(NULL, cropBuf, cropRowBytes * rh, selt_free_data_provider);
        if (!provider) {
            free(cropBuf);
            return copy_json_cstr(@[]);
        }
        CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
        CGImageRef img = CGImageCreate(
            rw, rh, 8, 32, cropRowBytes, cs,
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big,
            provider, NULL, false, kCGRenderingIntentDefault
        );
        CGColorSpaceRelease(cs);
        CGDataProviderRelease(provider);
        if (!img) {
            return copy_json_cstr(@[]);
        }

        NSMutableArray *spans = [NSMutableArray array];
        VNRecognizeTextRequest *req = [[VNRecognizeTextRequest alloc] initWithCompletionHandler:^(VNRequest *r, NSError *e) {
            if (e) return;
            double sx = fmax(0.01, (double)frame_w / fmax(1.0, (double)logical_w));
            double sy = fmax(0.01, (double)frame_h / fmax(1.0, (double)logical_h));
            for (VNRecognizedTextObservation *obs in r.results) {
                VNRecognizedText *top = [[obs topCandidates:1] firstObject];
                if (!top || top.string.length == 0) continue;
                // Vision boundingBox is normalized [0..1] with bottom-left origin.
                CGRect bb = obs.boundingBox;
                double px = (double)x0 + bb.origin.x * (double)rw;
                double py = (double)y0 + (1.0 - bb.origin.y - bb.size.height) * (double)rh;
                double pw = bb.size.width * (double)rw;
                double ph = bb.size.height * (double)rh;
                [spans addObject:@{
                    @"text": top.string,
                    @"confidence": @(top.confidence),
                    @"rect": @{
                        @"x": @((int)llround(px / sx)),
                        @"y": @((int)llround(py / sy)),
                        @"width": @((uint32_t)llround(fmax(1.0, pw / sx))),
                        @"height": @((uint32_t)llround(fmax(1.0, ph / sy))),
                    },
                }];
            }
        }];
        req.recognitionLevel = VNRequestTextRecognitionLevelAccurate;
        req.usesLanguageCorrection = YES;
        if (@available(macOS 13.0, *)) {
            req.automaticallyDetectsLanguage = YES;
        } else {
            req.recognitionLanguages = [NSLocale preferredLanguages];
        }

        VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithCGImage:img options:@{}];
        NSError *performErr = nil;
        [handler performRequests:@[req] error:&performErr];
        CGImageRelease(img);

        return copy_json_cstr(spans);
    }
}

// -----------------------------------------------------------------------------
// Breakthrough #3: Plane 2 (`CGEventPostToPid`) + Plane 3 (`MicroLeaseTeleport`)
// -----------------------------------------------------------------------------

static void activate_pid_if_needed(int32_t pid) {
    @autoreleasepool {
        if (pid <= 0) return;
        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
        if (front && front.processIdentifier == (pid_t)pid) return;
        NSRunningApplication *target = [NSRunningApplication runningApplicationWithProcessIdentifier:(pid_t)pid];
        if (!target || target.isTerminated) return;
        [target unhide];
        [target activateWithOptions:NSApplicationActivateAllWindows | NSApplicationActivateIgnoringOtherApps];
        for (int i = 0; i < 10; i++) {
            usleep(15000);
            NSRunningApplication *nowFront = [[NSWorkspace sharedWorkspace] frontmostApplication];
            if (nowFront && nowFront.processIdentifier == (pid_t)pid) break;
        }
        // If activating triggered a macOS Space slide, wait until the window settles on-screen.
        selt_mac_wait_window_settled(pid, 0);
    }
}

static void post_event_target(CGEventRef ev, int32_t pid, int allow_foreground) {
    if (!ev) return;
    if (allow_foreground) {
        CGEventPost(kCGHIDEventTap, ev);
    } else {
        CGEventPostToPid((pid_t)pid, ev);
    }
}

static void post_modifier_transitions(
    CGEventSourceRef src,
    int32_t pid,
    uint64_t flags,
    BOOL press,
    int allow_foreground
) {
    static const struct {
        uint64_t mask;
        CGKeyCode keycode;
    } kMods[] = {
        { (uint64_t)kCGEventFlagMaskControl, (CGKeyCode)kVK_Control },
        { (uint64_t)kCGEventFlagMaskAlternate, (CGKeyCode)kVK_Option },
        { (uint64_t)kCGEventFlagMaskShift, (CGKeyCode)kVK_Shift },
        { (uint64_t)kCGEventFlagMaskCommand, (CGKeyCode)kVK_Command },
    };
    uint64_t active = press ? 0 : flags;
    for (size_t idx = 0; idx < 4; idx++) {
        size_t i = press ? idx : (3 - idx);
        if ((flags & kMods[i].mask) == 0) continue;
        if (press) {
            active |= kMods[i].mask;
        } else {
            active &= ~kMods[i].mask;
        }
        CGEventRef ev = CGEventCreateKeyboardEvent(src, kMods[i].keycode, press);
        if (ev) {
            CGEventSetType(ev, kCGEventFlagsChanged);
            CGEventSetFlags(ev, (CGEventFlags)active);
            post_event_target(ev, pid, allow_foreground);
            CFRelease(ev);
        }
    }
}

static void post_plain_keycode(CGEventSourceRef src, int32_t pid, CGKeyCode keycode, int allow_foreground) {
    CGEventRef down = CGEventCreateKeyboardEvent(src, keycode, true);
    CGEventRef up = CGEventCreateKeyboardEvent(src, keycode, false);
    if (down && up) {
        CGEventSetFlags(down, 0);
        CGEventSetFlags(up, 0);
        post_event_target(down, pid, allow_foreground);
        usleep(4000);
        post_event_target(up, pid, allow_foreground);
    }
    if (down) CFRelease(down);
    if (up) CFRelease(up);
}

int selt_mac_post_click(
    int32_t pid,
    int32_t screen_x,
    int32_t screen_y,
    int button,
    uint32_t clicks,
    int allow_foreground
) {
    @autoreleasepool {
        CGPoint target = CGPointMake(screen_x, screen_y);
        CGMouseButton cgBtn = (button == 1) ? kCGMouseButtonCenter : (button == 2 ? kCGMouseButtonRight : kCGMouseButtonLeft);
        CGEventType downType = (button == 1) ? kCGEventOtherMouseDown : (button == 2 ? kCGEventRightMouseDown : kCGEventLeftMouseDown);
        CGEventType upType = (button == 1) ? kCGEventOtherMouseUp : (button == 2 ? kCGEventRightMouseUp : kCGEventLeftMouseUp);
        CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);

        if (!allow_foreground) {
            // Plane 2: Direct PID-targeted event without stealing cursor or focus.
            for (uint32_t c = 1; c <= clicks; c++) {
                CGEventRef down = CGEventCreateMouseEvent(src, downType, target, cgBtn);
                CGEventRef up = CGEventCreateMouseEvent(src, upType, target, cgBtn);
                if (down && up) {
                    CGEventSetFlags(down, 0);
                    CGEventSetFlags(up, 0);
                    CGEventSetIntegerValueField(down, kCGMouseEventClickState, (int64_t)c);
                    CGEventSetIntegerValueField(up, kCGMouseEventClickState, (int64_t)c);
                    CGEventPostToPid((pid_t)pid, down);
                    CGEventPostToPid((pid_t)pid, up);
                }
                if (down) CFRelease(down);
                if (up) CFRelease(up);
            }
            if (src) CFRelease(src);
            return 2; // TargetedPid
        }

        // Plane 3: Sub-50ms Micro-Lease Cursor Teleport with 250ms user-idle courtesy wait.
        activate_pid_if_needed(pid);
        if (!point_is_on_active_display(target)) {
            if (src) CFRelease(src);
            return -2; // Target point is off every active display (would silently clamp to edge).
        }
        for (int wait_i = 0; wait_i < 8; wait_i++) {
            CFTimeInterval idle = CGEventSourceSecondsSinceLastEventType(
                kCGEventSourceStateHIDSystemState,
                kCGEventMouseMoved
            );
            if (idle >= 0.25) break;
            usleep(40000);
        }
        CGEventRef curEv = CGEventCreate(NULL);
        CGPoint savedPos = curEv ? CGEventGetLocation(curEv) : target;
        if (curEv) CFRelease(curEv);

        // Move hardware cursor + post hover event with brief pacing so Chromium/AppKit registers
        // hit-testing before mousedown and delivers mouseup before cursor warps back.
        CGWarpMouseCursorPosition(target);
        CGEventRef move = CGEventCreateMouseEvent(src, kCGEventMouseMoved, target, cgBtn);
        if (move) {
            CGEventSetFlags(move, 0);
            CGEventPost(kCGHIDEventTap, move);
            CFRelease(move);
        }
        usleep(12000);

        for (uint32_t c = 1; c <= clicks; c++) {
            CGEventRef down = CGEventCreateMouseEvent(src, downType, target, cgBtn);
            CGEventRef up = CGEventCreateMouseEvent(src, upType, target, cgBtn);
            if (down) {
                CGEventSetFlags(down, 0);
                CGEventSetIntegerValueField(down, kCGMouseEventClickState, (int64_t)c);
                CGEventPost(kCGHIDEventTap, down);
                CFRelease(down);
            }
            usleep(14000);
            if (up) {
                CGEventSetFlags(up, 0);
                CGEventSetIntegerValueField(up, kCGMouseEventClickState, (int64_t)c);
                CGEventPost(kCGHIDEventTap, up);
                CFRelease(up);
            }
            if (c < clicks) usleep(25000);
        }
        usleep(18000);
        if (src) CFRelease(src);
        // Teleport cursor right back so user never loses pointer position.
        CGWarpMouseCursorPosition(savedPos);
        return 3; // MicroLeaseTeleport
    }
}

int selt_mac_post_text(int32_t pid, const char *utf8_text, int allow_foreground) {
    @autoreleasepool {
        if (!utf8_text) return 0;
        NSString *text = [NSString stringWithUTF8String:utf8_text];
        if (!text || text.length == 0) return 2;
        NSUInteger len = text.length;
        UniChar *buf = (UniChar *)malloc(sizeof(UniChar) * len);
        if (!buf) return 0;
        [text getCharacters:buf range:NSMakeRange(0, len)];

        // Use a private CGEventSource and explicit flags=0 so prior Cmd/Shift chords never
        // leak into typed text. Send one character (or surrogate pair) per key event with brief
        // pacing so AppKit apps (Calculator, TextEdit, Electron) never drop multi-char chunks.
        CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);
        if (allow_foreground) {
            activate_pid_if_needed(pid);
        }
        useconds_t paceUs = (len <= 256) ? 4000 : 1000;
        for (NSUInteger off = 0; off < len; ) {
            UniChar ch = buf[off];
            if (ch == '\r' || ch == '\n') {
                post_plain_keycode(src, pid, (CGKeyCode)kVK_Return, allow_foreground);
                off += (ch == '\r' && off + 1 < len && buf[off + 1] == '\n') ? 2 : 1;
                usleep(paceUs);
                continue;
            }
            if (ch == '\t') {
                post_plain_keycode(src, pid, (CGKeyCode)kVK_Tab, allow_foreground);
                off += 1;
                usleep(paceUs);
                continue;
            }
            NSUInteger unitLen = 1;
            if (CFStringIsSurrogateHighCharacter(ch) && off + 1 < len && CFStringIsSurrogateLowCharacter(buf[off + 1])) {
                unitLen = 2;
            }
            CGEventRef down = CGEventCreateKeyboardEvent(src, 0, true);
            CGEventRef up = CGEventCreateKeyboardEvent(src, 0, false);
            if (down && up) {
                CGEventSetFlags(down, 0);
                CGEventSetFlags(up, 0);
                CGEventKeyboardSetUnicodeString(down, unitLen, buf + off);
                CGEventKeyboardSetUnicodeString(up, unitLen, buf + off);
                post_event_target(down, pid, allow_foreground);
                post_event_target(up, pid, allow_foreground);
            }
            if (down) CFRelease(down);
            if (up) CFRelease(up);
            off += unitLen;
            if (off < len) usleep(paceUs);
        }
        if (src) CFRelease(src);
        free(buf);
        return allow_foreground ? 3 : 2;
    }
}

static int resolve_char_in_input_source(
    TISInputSourceRef source,
    UniChar target,
    uint16_t *out_keycode,
    uint64_t *out_flags
) {
    if (!source || !out_keycode || !out_flags) return 0;
    CFDataRef layoutData = (CFDataRef)TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
    if (!layoutData) return 0;
    const UCKeyboardLayout *layout = (const UCKeyboardLayout *)CFDataGetBytePtr(layoutData);
    if (!layout) return 0;

    static const struct {
        UInt32 carbonMods;
        uint64_t cgFlags;
    } kLevels[] = {
        { 0, 0 },
        { (UInt32)(shiftKey >> 8), (uint64_t)kCGEventFlagMaskShift },
        { (UInt32)(optionKey >> 8), (uint64_t)kCGEventFlagMaskAlternate },
        { (UInt32)((shiftKey | optionKey) >> 8), (uint64_t)(kCGEventFlagMaskShift | kCGEventFlagMaskAlternate) },
    };

    UInt32 kbdType = (UInt32)LMGetKbdType();
    for (size_t li = 0; li < sizeof(kLevels) / sizeof(kLevels[0]); li++) {
        for (uint16_t kc = 0; kc < 128; kc++) {
            UInt32 deadKeyState = 0;
            UniChar chars[4] = { 0 };
            UniCharCount actualLen = 0;
            // optionBits = 0 (not NoDeadKeysMask) so dead keys report deadKeyState != 0 and
            // are skipped instead of stalling subsequent keystrokes in composition mode.
            OSStatus st = UCKeyTranslate(
                layout,
                kc,
                kUCKeyActionDown,
                kLevels[li].carbonMods,
                kbdType,
                0,
                &deadKeyState,
                4,
                &actualLen,
                chars
            );
            if (st == noErr && deadKeyState == 0 && actualLen == 1 && chars[0] == target) {
                *out_keycode = kc;
                *out_flags = kLevels[li].cgFlags;
                return 1;
            }
        }
    }
    return 0;
}

int selt_mac_resolve_char_key(uint32_t codepoint, uint16_t *out_keycode, uint64_t *out_flags) {
    if (codepoint == 0 || codepoint > 0xFFFF || !out_keycode || !out_flags) return 0;
    // Carbon TIS APIs assert main-thread execution on modern macOS.
    if (![NSThread isMainThread]) return 0;
    UniChar target = (UniChar)codepoint;

    // 1. Try the active keyboard layout (handles Spanish ISO, AZERTY, QWERTZ, Dvorak, Cyrillic,
    //    Arabic, Hebrew, Greek, Turkish, etc. natively).
    TISInputSourceRef current = TISCopyCurrentKeyboardLayoutInputSource();
    if (current) {
        int found = resolve_char_in_input_source(current, target, out_keycode, out_flags);
        CFRelease(current);
        if (found) return 1;
    }

    // 2. Fallback to the active ASCII-capable layout (handles Command shortcuts like Cmd+C/Cmd+V
    //    when a non-Latin layout or CJK IME is active, matching macOS system shortcut behavior).
    TISInputSourceRef ascii = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
    if (ascii) {
        int found = resolve_char_in_input_source(ascii, target, out_keycode, out_flags);
        CFRelease(ascii);
        if (found) return 1;
    }
    return 0;
}

int selt_mac_post_key(int32_t pid, uint16_t keycode, uint64_t flags, int allow_foreground) {
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);
    CGEventRef down = CGEventCreateKeyboardEvent(src, (CGKeyCode)keycode, true);
    CGEventRef up = CGEventCreateKeyboardEvent(src, (CGKeyCode)keycode, false);
    if (!down || !up) {
        if (down) CFRelease(down);
        if (up) CFRelease(up);
        if (src) CFRelease(src);
        return 0;
    }
    // Always set explicit flags (including 0) so synthetic key events never inherit stuck
    // global HID modifier state, and pair modifier chords with FlagsChanged press/release.
    CGEventSetFlags(down, (CGEventFlags)flags);
    CGEventSetFlags(up, (CGEventFlags)flags);
    if (allow_foreground) {
        activate_pid_if_needed(pid);
    }
    if (flags != 0) {
        post_modifier_transitions(src, pid, flags, YES, allow_foreground);
        usleep(4000);
    }
    post_event_target(down, pid, allow_foreground);
    usleep(8000);
    post_event_target(up, pid, allow_foreground);
    if (flags != 0) {
        usleep(4000);
        post_modifier_transitions(src, pid, flags, NO, allow_foreground);
        usleep(8000);
    } else {
        usleep(6000);
    }
    CFRelease(down);
    CFRelease(up);
    if (src) CFRelease(src);
    return allow_foreground ? 3 : 2;
}

int selt_mac_post_scroll(int32_t pid, int32_t screen_x, int32_t screen_y, int32_t dx, int32_t dy, int allow_foreground) {
    CGPoint pt = CGPointMake(screen_x, screen_y);
    if (allow_foreground) {
        activate_pid_if_needed(pid);
        if (!point_is_on_active_display(pt)) return -2;
    }
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);
    CGEventRef ev = CGEventCreateScrollWheelEvent(src, kCGScrollEventUnitPixel, 2, dy, dx);
    if (!ev) {
        if (src) CFRelease(src);
        return 0;
    }
    CGEventSetFlags(ev, 0);
    CGEventSetLocation(ev, pt);
    if (allow_foreground) {
        CGEventPost(kCGHIDEventTap, ev);
    } else {
        CGEventPostToPid((pid_t)pid, ev);
    }
    CFRelease(ev);
    if (src) CFRelease(src);
    return allow_foreground ? 3 : 2;
}

int selt_mac_post_drag(
    int32_t pid,
    int32_t from_x,
    int32_t from_y,
    int32_t to_x,
    int32_t to_y,
    uint8_t steps,
    int allow_foreground
) {
    CGPoint start = CGPointMake(from_x, from_y);
    CGPoint end = CGPointMake(to_x, to_y);
    if (allow_foreground) {
        activate_pid_if_needed(pid);
        if (!point_is_on_active_display(start) || !point_is_on_active_display(end)) return -2;
    }
    CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStatePrivate);
    CGEventRef curEv = CGEventCreate(NULL);
    CGPoint savedPos = curEv ? CGEventGetLocation(curEv) : start;
    if (curEv) CFRelease(curEv);

    if (allow_foreground) {
        CGWarpMouseCursorPosition(start);
        usleep(10000);
    }
    CGEventRef down = CGEventCreateMouseEvent(src, kCGEventLeftMouseDown, start, kCGMouseButtonLeft);
    if (down) {
        CGEventSetFlags(down, 0);
        if (allow_foreground) CGEventPost(kCGHIDEventTap, down);
        else CGEventPostToPid((pid_t)pid, down);
        CFRelease(down);
    }
    uint8_t n = steps < 2 ? 2 : steps;
    for (uint8_t i = 1; i <= n; i++) {
        double t = (double)i / (double)n;
        CGPoint p = CGPointMake(from_x + (to_x - from_x) * t, from_y + (to_y - from_y) * t);
        CGEventRef drag = CGEventCreateMouseEvent(src, kCGEventLeftMouseDragged, p, kCGMouseButtonLeft);
        if (drag) {
            CGEventSetFlags(drag, 0);
            if (allow_foreground) CGEventPost(kCGHIDEventTap, drag);
            else CGEventPostToPid((pid_t)pid, drag);
            CFRelease(drag);
        }
        usleep(12000);
    }
    CGEventRef up = CGEventCreateMouseEvent(src, kCGEventLeftMouseUp, end, kCGMouseButtonLeft);
    if (up) {
        CGEventSetFlags(up, 0);
        if (allow_foreground) CGEventPost(kCGHIDEventTap, up);
        else CGEventPostToPid((pid_t)pid, up);
        CFRelease(up);
    }
    if (allow_foreground) {
        usleep(15000);
        CGWarpMouseCursorPosition(savedPos);
    }
    if (src) CFRelease(src);
    return allow_foreground ? 3 : 2;
}
