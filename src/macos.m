#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <os/log.h>

void quota_log_fallback(const char *stage, const char *result) {
    static os_log_t log;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ log = os_log_create("local.codexreset.desktop", "startup"); });
    os_log_error(log, "file_unavailable %{public}s %{public}s", stage, result);
}

static CGDirectDisplayID screenID(NSScreen *screen) {
    return [screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue];
}

unsigned quota_pointer_display(void) {
    for (NSScreen *screen in NSScreen.screens)
        if (NSPointInRect(NSEvent.mouseLocation, screen.frame)) return screenID(screen);
    return CGMainDisplayID();
}

void quota_place_window(void *rawWindow, unsigned display) {
    NSWindow *window = (__bridge NSWindow *)rawWindow;
    NSScreen *target = NSScreen.screens.firstObject;
    for (NSScreen *screen in NSScreen.screens)
        if (screenID(screen) == display) target = screen;
    if (!target) return;
    NSRect area = target.visibleFrame, frame = window.frame;
    if (!NSContainsRect(area, frame)) {
        frame.size.width = MIN(frame.size.width, area.size.width);
        frame.size.height = MIN(frame.size.height, area.size.height);
        frame.origin = NSMakePoint(NSMidX(area) - frame.size.width / 2,
                                   NSMidY(area) - frame.size.height / 2);
        [window setFrame:frame display:YES];
    }
    window.collectionBehavior |= NSWindowCollectionBehaviorMoveToActiveSpace;
    [NSApp activateIgnoringOtherApps:YES];
    [window makeKeyAndOrderFront:nil];
}

// Only aggregate this process's on-screen status windows. Window names, other
// applications and hardware identifiers never enter the diagnostic record.
void quota_display_summary(unsigned *count, unsigned *location) {
    *count = (unsigned)NSScreen.screens.count;
    *location = 0;
    NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly, kCGNullWindowID));
    for (NSDictionary *w in windows) {
        if ([w[(id)kCGWindowOwnerPID] intValue] != NSProcessInfo.processInfo.processIdentifier ||
            [w[(id)kCGWindowLayer] intValue] != CGWindowLevelForKey(kCGStatusWindowLevelKey)) continue;
        CGRect rect;
        if (!CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)w[(id)kCGWindowBounds], &rect)) continue;
        CGPoint p = CGPointMake(CGRectGetMidX(rect), CGRectGetMidY(rect));
        for (NSScreen *screen in NSScreen.screens) {
            CGDirectDisplayID display = screenID(screen);
            if (CGRectContainsPoint(CGDisplayBounds(display), p)) *location |= display == CGMainDisplayID() ? 1 : 2;
        }
    }
}

void quota_observe_displays(void (*callback)(void)) {
    [NSNotificationCenter.defaultCenter addObserverForName:NSApplicationDidChangeScreenParametersNotification
        object:nil queue:NSOperationQueue.mainQueue usingBlock:^(NSNotification *note) { (void)note; callback(); }];
}

void quota_alert(void) {
    NSAlert *alert = [[NSAlert alloc] init];
    alert.messageText = @"Codex Reset 창을 열지 못했습니다.";
    alert.informativeText = @"Finder → 이동 → 폴더로 이동:\n~/Library/Logs/local.codexreset.desktop/";
    [alert addButtonWithTitle:@"확인"];
    [alert runModal];
}

static void drawLabel(NSString *s, NSFont *font, NSRect cell) {
    NSDictionary *attrs = @{NSFontAttributeName: font, NSForegroundColorAttributeName: NSColor.blackColor};
    NSSize size = [s sizeWithAttributes:attrs];
    [s drawAtPoint:NSMakePoint(round(NSMidX(cell) - size.width/2), NSMidY(cell) - size.height/2)
      withAttributes:attrs];
}

// A slash only occurs in an Antigravity slot: five-hour / weekly remaining.
static void drawSlot(NSString *s, NSFont *font, NSRect cell) {
    NSArray<NSString *> *parts = [s componentsSeparatedByString:@"/"];
    if (parts.count != 2) {
        drawLabel(s, font, cell);
        return;
    }
    CGFloat pointSize = NSHeight(cell) > 12 ? 11 : 8;
    NSFont *digits = [NSFont monospacedDigitSystemFontOfSize:pointSize weight:NSFontWeightMedium];
    CGFloat naturalWidth = [s sizeWithAttributes:@{NSFontAttributeName:digits}].width;
    if (naturalWidth > NSWidth(cell))
        digits = [NSFont monospacedDigitSystemFontOfSize:pointSize * NSWidth(cell) / naturalWidth
                                                  weight:NSFontWeightMedium];
    NSDictionary *attrs = @{NSFontAttributeName:digits};
    NSSize first = [parts[0] sizeWithAttributes:attrs];
    CGFloat slash = [@"/" sizeWithAttributes:attrs].width;
    CGFloat last = [parts[1] sizeWithAttributes:attrs].width;
    CGFloat x = NSMidX(cell) - (first.width + slash + last)/2;
    CGFloat lift = MAX(0, (NSHeight(cell) - first.height)/2);
    drawLabel(parts[0], digits, NSMakeRect(x, NSMinY(cell) + lift, first.width, NSHeight(cell)));
    x += first.width;
    drawLabel(@"/", digits, NSMakeRect(x, NSMinY(cell), slash, NSHeight(cell)));
    drawLabel(parts[1], digits, NSMakeRect(x + slash, NSMinY(cell) - lift, last, NSHeight(cell)));
}

bool quota_render(void *rawItem, const char *const *labels, size_t count, const char *description) {
    NSStatusItem *item = (__bridge NSStatusItem *)rawItem;
    NSStatusBarButton *button = item.button;
    if (!button || count < 1 || count > 3) return false;
    NSMutableArray<NSString *> *text = [NSMutableArray arrayWithCapacity:count];
    for (size_t i=0; i<count; i++) [text addObject:[NSString stringWithUTF8String:labels[i]]];
    NSString *detail = [NSString stringWithUTF8String:description];
    button.toolTip = detail;
    [button setAccessibilityLabel:detail];
    NSFont *font = [NSFont menuBarFontOfSize:0];
    if (count == 1 && ![text[0] containsString:@"/"]) {
        button.image = nil;
        button.imagePosition = NSNoImage;
        button.title = text[0];
        item.length = MAX(NSStatusBar.systemStatusBar.thickness,
            ceil([text[0] sizeWithAttributes:@{NSFontAttributeName:font}].width) + 8);
        return true;
    }
    NSDictionary *attrs = @{NSFontAttributeName:font};
    CGFloat width = ceil(MAX([@"100%" sizeWithAttributes:attrs].width,
                             [@"<1%" sizeWithAttributes:attrs].width));
    CGFloat secondX = width + 3;
    CGFloat height = MIN(22, NSStatusBar.systemStatusBar.thickness);
    NSFont *small = [NSFont monospacedDigitSystemFontOfSize:9 weight:NSFontWeightMedium];
    NSImage *image = [NSImage imageWithSize:NSMakeSize(count == 1 ? width : secondX + width, height) flipped:NO
      drawingHandler:^BOOL(NSRect dest) {
        (void)dest;
        drawSlot(text[0], font, NSMakeRect(0, 0, width, height));
        if (count == 2) drawSlot(text[1], font, NSMakeRect(secondX, 0, width, height));
        if (count == 3) {
            drawSlot(text[1], small, NSMakeRect(secondX, height/2, width, height/2));
            drawSlot(text[2], small, NSMakeRect(secondX, 0, width, height/2));
        }
        return YES;
    }];
    image.template = YES;
    button.title = @"";
    button.imagePosition = NSImageOnly;
    button.image = image;
    item.length = image.size.width + 8;
    return true;
}
