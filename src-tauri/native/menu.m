// The glass panel behind the menu-bar icon, driven from menu.rs.
//
// A non-activating NSPanel rather than an NSMenu. An NSMenu runs a modal
// tracking loop on the main thread and cannot be given a material; this panel
// takes mouse events without ever becoming key, so the app the user is
// dictating into keeps its focus and the synthetic Command+V still lands there.
#import <AppKit/AppKit.h>

void see_readback_app_terminated(int pid);

void see_watch_app_termination(void) {
    [[[NSWorkspace sharedWorkspace] notificationCenter]
        addObserverForName:NSWorkspaceDidTerminateApplicationNotification
        object:nil queue:nil usingBlock:^(NSNotification *notification) {
            NSRunningApplication *app = notification.userInfo[NSWorkspaceApplicationKey];
            if (app) see_readback_app_terminated(app.processIdentifier);
        }];
}

void see_windows_close_on_command_q(void) {
    [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown handler:^NSEvent *(NSEvent *event) {
        NSEventModifierFlags flags = event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
        NSWindow *window = NSApp.keyWindow;
        if (event.keyCode == 12 && flags == NSEventModifierFlagCommand &&
            [@[ @"Library", @"Settings" ] containsObject:window.title]) {
            [window close];
            return nil;
        }
        return event;
    }];
}

typedef struct {
    const char *id;
    const char *label;
    const char *note;
    const char *symbol;
    int kind;
} SeeMenuRow;

enum {
    SeeRowItem = 0,
    SeeRowLatest = 1,
    SeeRowHint = 2,
    SeeRowSeparator = 3,
    SeeRowRecent = 4,
    SeeRowFooter = 5
};

typedef void (*SeeMenuPick)(const char *);
void see_menu_pick(NSString *identifier);

static const CGFloat kPanelWidth = 300.0;
static const CGFloat kItemHeight = 28.0;
static const CGFloat kHintHeight = 22.0;
static const CGFloat kSeparatorHeight = 11.0;
static const CGFloat kFooterHeight = 30.0;
static const CGFloat kMoreWidth = 30.0;
static const CGFloat kPadding = 8.0;
// One left edge for every row. Glyphs share a column there, as wide as the
// widest of them, so the text beside them has one edge too.
static const CGFloat kTextLeft = 10.0;
static const CGFloat kSymbolCenter = 19.0;
static const CGFloat kSymbolLeft = 35.0;
static const CGFloat kTextRight = 10.0;
static const CGFloat kSingleLine = 17.0;
static const CGFloat kCaptionHeight = 15.0;
static const CGFloat kLatestInset = 9.0;
static const CGFloat kLatestGap = 6.0;
// The newest dictation is the one people come back for, so it gets enough
// lines to recognise. The rest is an ellipsis; the whole text is copied.
static const NSInteger kMaxLatestLines = 5;
static const CGFloat kCornerRadius = 18.0;
static const CGFloat kMenuBarGap = 6.0;

@interface SeeMenuPanel : NSPanel
@end

@implementation SeeMenuPanel
- (BOOL)canBecomeKeyWindow {
    return NO;
}
- (BOOL)canBecomeMainWindow {
    return NO;
}
@end

@interface SeeMenuRowView : NSView
@property(copy) NSString *rowId;
// What a recent row shows at rest, and the copy glyph that takes its place
// under the pointer.
@property(strong) NSView *note;
@property(strong) NSView *action;
// Set on the button that opens a menu instead of being a pick itself: pairs
// of an id and its title.
@property(copy) NSArray<NSArray<NSString *> *> *menuItems;
@property(nonatomic, assign) BOOL highlighted;
@end

// True while the three-dot menu tracks the pointer. A redraw then would free
// the button the menu is still running inside, so the panel waits.
static BOOL gMenuOpen = NO;

@implementation SeeMenuRowView {
    NSTrackingArea *_tracking;
}

- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    if (_tracking) [self removeTrackingArea:_tracking];
    NSPoint mouse = [self convertPoint:[self.window convertPointFromScreen:NSEvent.mouseLocation]
                              fromView:nil];
    BOOL inside = self.window != nil && NSPointInRect(mouse, self.bounds);
    NSTrackingAreaOptions options = NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways;
    if (inside) options |= NSTrackingAssumeInside;
    _tracking = [[NSTrackingArea alloc]
        initWithRect:self.bounds
             options:options
               owner:self
            userInfo:nil];
    [self addTrackingArea:_tracking];
    self.highlighted = inside && self.rowId != nil;
}

- (void)setHighlighted:(BOOL)highlighted {
    _highlighted = highlighted;
    if (self.action) {
        self.action.hidden = !highlighted;
        self.note.hidden = highlighted;
    }
    self.needsDisplay = YES;
}

- (void)mouseEntered:(NSEvent *__unused)event {
    if (self.rowId) self.highlighted = YES;
}

- (void)mouseExited:(NSEvent *__unused)event {
    self.highlighted = NO;
}

- (void)drawRect:(NSRect __unused)dirty {
    if (!self.highlighted) return;
    NSBezierPath *fill = [NSBezierPath bezierPathWithRoundedRect:self.bounds
                                                        xRadius:kCornerRadius - kPadding
                                                        yRadius:kCornerRadius - kPadding];
    [[NSColor.labelColor colorWithAlphaComponent:0.08] setFill];
    [fill fill];
}

// The app is never active and the panel never becomes key, so every click on a
// row is a first-mouse click, which NSView drops by default. Claiming it here,
// and claiming the mouseDown that would otherwise walk up the responder chain,
// is what makes AppKit deliver the matching mouseUp back to this view.
- (BOOL)acceptsFirstMouse:(NSEvent *__unused)event {
    return YES;
}

- (void)mouseDown:(NSEvent *__unused)event {
}

- (void)mouseUp:(NSEvent *__unused)event {
    [self accessibilityPerformPress];
}

- (BOOL)accessibilityPerformPress {
    if (!self.rowId) return NO;
    if (!self.menuItems) {
        see_menu_pick(self.rowId);
        return YES;
    }
    // Two rare actions do not earn a second panel. This menu is modal like
    // any other, but it is on screen for a moment and takes no focus.
    NSMenu *menu = [[NSMenu alloc] init];
    menu.autoenablesItems = NO;
    for (NSArray<NSString *> *item in self.menuItems) {
        if (item.firstObject.length == 0 && [item.lastObject isEqualToString:@"-"]) {
            [menu addItem:[NSMenuItem separatorItem]];
            continue;
        }
        NSMenuItem *entry = [menu addItemWithTitle:item.lastObject
                                            action:@selector(pickMenuItem:)
                                     keyEquivalent:@""];
        entry.target = self;
        entry.representedObject = item.firstObject;
        entry.enabled = item.firstObject.length > 0;
    }
    self.highlighted = NO;
    gMenuOpen = YES;
    [menu popUpMenuPositioningItem:nil atLocation:NSMakePoint(0, -4) inView:self];
    gMenuOpen = NO;
    return YES;
}

- (void)pickMenuItem:(NSMenuItem *)item {
    see_menu_pick(item.representedObject);
}
@end

static SeeMenuPanel *gPanel = nil;
static NSView *gShell = nil;
static NSView *gBody = nil;
static SeeMenuPick gPick = NULL;
static id gGlobalMonitor = nil;
static id gLocalMonitor = nil;

// The pick arrives inside -[SeeMenuRowView mouseUp:]. Redrawing there would
// free the view AppKit is still dispatching into, so the handler runs on the
// next turn of the loop instead.
void see_menu_pick(NSString *identifier) {
    if (!gPick) return;
    NSString *held = [identifier copy];
    dispatch_async(dispatch_get_main_queue(), ^{ gPick(held.UTF8String); });
}

static NSFont *item_font(void) {
    return [NSFont systemFontOfSize:13];
}

static NSFont *note_font(void) {
    return [NSFont monospacedDigitSystemFontOfSize:11 weight:NSFontWeightRegular];
}

static NSTextField *label_field(NSString *text, NSFont *font, NSColor *color,
                                NSInteger maxLines) {
    NSTextField *field = [NSTextField labelWithString:text];
    field.font = font;
    field.textColor = color;
    field.maximumNumberOfLines = maxLines;
    if (maxLines > 1) {
        // Truncating tail is a single-line mode: a cell in it never wraps, no
        // matter how many lines it is allowed. Wrapping plus
        // `truncatesLastVisibleLine` is the pair that fills the lines and then
        // ends the last one in an ellipsis.
        field.lineBreakMode = NSLineBreakByWordWrapping;
        field.cell.wraps = YES;
        field.usesSingleLineMode = NO;
        field.cell.truncatesLastVisibleLine = YES;
    } else {
        field.lineBreakMode = NSLineBreakByTruncatingTail;
    }
    return field;
}

/// A symbol at its own size. Symbols differ in width, and an image view made
/// smaller than one shrinks it, which thins its lines beside the others.
static NSImageView *symbol_view(NSString *name, CGFloat size, NSColor *color, CGFloat x, CGFloat y) {
    NSImageView *view = [NSImageView
        imageViewWithImage:[NSImage imageWithSystemSymbolName:name accessibilityDescription:nil]];
    view.symbolConfiguration =
        [NSImageSymbolConfiguration configurationWithPointSize:size weight:NSFontWeightMedium];
    view.contentTintColor = color;
    view.imageScaling = NSImageScaleNone;
    view.frame = NSMakeRect(x - 12, y - 12, 24, 24);
    return view;
}

static CGFloat item_line_height(void) {
    NSFont *font = item_font();
    return ceil(font.ascender - font.descender + font.leading);
}

/// How tall the newest dictation wraps, up to [`kMaxLatestLines`] lines.
/// Measured 4pt narrower than the field it lands in, because the cell insets
/// its text and a line counted short would be the one the frame clips.
static CGFloat latest_text_height(NSString *text) {
    CGFloat line = item_line_height();
    CGFloat textWidth = kPanelWidth - kPadding * 2 - kTextLeft - kTextRight - 4;
    NSRect box = [text boundingRectWithSize:NSMakeSize(textWidth, CGFLOAT_MAX)
                                    options:NSStringDrawingUsesLineFragmentOrigin
                                 attributes:@{NSFontAttributeName : item_font()}];
    CGFloat lines = MAX(1.0, MIN(round(NSHeight(box) / line), (CGFloat)kMaxLatestLines));
    return lines * line;
}

static CGFloat row_height(const SeeMenuRow *row) {
    switch (row->kind) {
        case SeeRowSeparator: return kSeparatorHeight;
        case SeeRowHint: return kHintHeight;
        case SeeRowFooter: return kFooterHeight;
        case SeeRowLatest:
            return latest_text_height(@(row->label)) + kLatestGap + kCaptionHeight + kLatestInset * 2;
        default: return kItemHeight;
    }
}

static NSTextField *hint_field(NSString *text) {
    NSFont *font = [NSFont systemFontOfSize:11];
    NSTextField *field = label_field(text, font, NSColor.secondaryLabelColor, 1);
    NSRange globe = [text rangeOfString:@"🌐"];
    if (globe.location == NSNotFound) return field;
    NSImageSymbolConfiguration *config = [[NSImageSymbolConfiguration
        configurationWithPointSize:11 weight:NSFontWeightRegular]
        configurationByApplyingConfiguration:[NSImageSymbolConfiguration
            configurationWithPaletteColors:@[NSColor.secondaryLabelColor]]];
    NSTextAttachment *key = [[NSTextAttachment alloc] init];
    key.image = [[NSImage imageWithSystemSymbolName:@"globe" accessibilityDescription:@"Globe"]
        imageWithSymbolConfiguration:config];
    NSMutableAttributedString *styled = [[NSMutableAttributedString alloc]
        initWithString:text
            attributes:@{NSFontAttributeName : font,
                         NSForegroundColorAttributeName : NSColor.secondaryLabelColor}];
    [styled replaceCharactersInRange:globe
                withAttributedString:[NSAttributedString attributedStringWithAttachment:key]];
    field.attributedStringValue = styled;
    return field;
}

/// The newest dictation: its words, then when it was said and what a click does.
static void fill_latest(SeeMenuRowView *view, NSString *text, NSString *note) {
    CGFloat width = NSWidth(view.frame) - kTextLeft - kTextRight;
    CGFloat height = latest_text_height(text);
    NSTextField *words = label_field(text, item_font(), NSColor.labelColor, kMaxLatestLines);
    words.frame = NSMakeRect(kTextLeft, NSHeight(view.frame) - kLatestInset - height, width, height);
    [view addSubview:words];

    NSTextField *copy = label_field(@"Copy", [NSFont systemFontOfSize:11 weight:NSFontWeightMedium],
                                    NSColor.labelColor, 1);
    [copy sizeToFit];
    CGFloat copyWidth = NSWidth(copy.frame);
    CGFloat right = NSWidth(view.frame) - kTextRight;
    copy.frame = NSMakeRect(right - copyWidth, kLatestInset, copyWidth, kCaptionHeight);
    [view addSubview:copy];
    [view addSubview:symbol_view(@"doc.on.doc", 10, NSColor.labelColor, right - copyWidth - 11,
                                 kLatestInset + kCaptionHeight / 2)];

    NSTextField *when = label_field(note, note_font(), NSColor.secondaryLabelColor, 1);
    when.frame = NSMakeRect(kTextLeft, kLatestInset, width - copyWidth - 24, kCaptionHeight);
    [view addSubview:when];
}

/// One line of an older item, with its time at the right edge.
static void fill_recent(SeeMenuRowView *view, NSString *text, NSString *note, NSString *symbol) {
    CGFloat width = NSWidth(view.frame), height = NSHeight(view.frame);
    NSTextField *when = label_field(note, note_font(), NSColor.secondaryLabelColor, 1);
    [when sizeToFit];
    CGFloat whenWidth = NSWidth(when.frame);
    when.frame = NSMakeRect(width - kTextRight - whenWidth, (height - kCaptionHeight) / 2,
                            whenWidth, kCaptionHeight);
    [view addSubview:when];
    view.note = when;
    // A meeting opens in the Library, so its row promises no copy.
    if (![symbol isEqualToString:@"person.2.fill"]) {
        view.action = symbol_view(@"doc.on.doc", 11, NSColor.labelColor, width - kTextRight - 7,
                                  height / 2);
        view.action.hidden = YES;
        [view addSubview:view.action];
    }

    CGFloat left = symbol ? kSymbolLeft : kTextLeft;
    if (symbol) {
        [view addSubview:symbol_view(symbol, 11, NSColor.secondaryLabelColor, kSymbolCenter,
                                     height / 2)];
    }
    NSTextField *words = label_field(text, item_font(), NSColor.labelColor, 1);
    words.frame = NSMakeRect(left, (height - kSingleLine) / 2,
                             NSMinX(when.frame) - left - 12, kSingleLine);
    [view addSubview:words];
}

static void fill_item(SeeMenuRowView *view, NSString *text, NSString *symbol) {
    CGFloat height = NSHeight(view.frame);
    CGFloat left = symbol ? kSymbolLeft : kTextLeft;
    if (symbol) {
        NSColor *color = NSColor.secondaryLabelColor;
        if ([symbol hasPrefix:@"exclamationmark"]) color = NSColor.systemOrangeColor;
        if ([symbol hasPrefix:@"stop"]) color = NSColor.systemRedColor;
        [view addSubview:symbol_view(symbol, 12, color, kSymbolCenter, height / 2)];
    }
    NSTextField *words = label_field(text, item_font(), NSColor.labelColor, 1);
    words.frame = NSMakeRect(left, (height - kSingleLine) / 2,
                             NSWidth(view.frame) - left - kTextRight, kSingleLine);
    [view addSubview:words];
}

/// The last line: the word counts, which open Statistics, and a button for the
/// actions too rare to have a row. `note` holds one line for each of those, an
/// id and a title with a tab between them. A title without an id is a heading,
/// and `-` without one is a hairline.
static void add_footer(const SeeMenuRow *row, CGFloat y, CGFloat h) {
    CGFloat right = kPanelWidth - kPadding;
    SeeMenuRowView *more =
        [[SeeMenuRowView alloc] initWithFrame:NSMakeRect(right - kMoreWidth, y, kMoreWidth, h)];
    NSMutableArray<NSArray<NSString *> *> *items = [NSMutableArray array];
    for (NSString *line in [@(row->note) componentsSeparatedByString:@"\n"]) {
        NSArray<NSString *> *item = [line componentsSeparatedByString:@"\t"];
        if (item.count == 2) [items addObject:item];
    }
    more.rowId = @"more";
    more.menuItems = items;
    [more addSubview:symbol_view(@"ellipsis", 13, NSColor.labelColor, kMoreWidth / 2, h / 2)];
    more.accessibilityElement = YES;
    more.accessibilityRole = NSAccessibilityButtonRole;
    more.accessibilityLabel = @"More";
    [gBody addSubview:more];

    NSString *stats = @(row->label);
    if (!stats.length) return;
    NSRect frame = NSMakeRect(kPadding, y, NSMinX(more.frame) - kPadding - 4, h);
    SeeMenuRowView *view = [[SeeMenuRowView alloc] initWithFrame:frame];
    view.rowId = row->id ? @(row->id) : nil;
    NSTextField *text = label_field(stats, note_font(), NSColor.secondaryLabelColor, 1);
    text.frame = NSMakeRect(kTextLeft, (h - kCaptionHeight) / 2, NSWidth(frame) - kTextLeft - 4,
                            kCaptionHeight);
    [view addSubview:text];
    view.accessibilityElement = YES;
    view.accessibilityRole = NSAccessibilityButtonRole;
    view.accessibilityLabel = [@"Statistics, " stringByAppendingString:stats];
    [gBody addSubview:view];
}

static CGFloat fill_body(const SeeMenuRow *rows, int count) {
    CGFloat height = kPadding * 2;
    for (int i = 0; i < count; i++) height += row_height(&rows[i]);
    gBody.frame = NSMakeRect(0, 0, kPanelWidth, height);
    [gBody.subviews makeObjectsPerformSelector:@selector(removeFromSuperview)];

    CGFloat y = height - kPadding;
    for (int i = 0; i < count; i++) {
        const SeeMenuRow *row = &rows[i];
        CGFloat h = row_height(row);
        y -= h;
        if (row->kind == SeeRowFooter) {
            add_footer(row, y, h);
            continue;
        }
        if (row->kind == SeeRowSeparator) {
            CGFloat inset = kPadding + kTextLeft;
            NSBox *line = [[NSBox alloc]
                initWithFrame:NSMakeRect(inset, y + (h - 1) / 2, kPanelWidth - inset * 2, 1)];
            line.boxType = NSBoxSeparator;
            [gBody addSubview:line];
            continue;
        }

        NSRect frame = NSMakeRect(kPadding, y, kPanelWidth - kPadding * 2, h);
        SeeMenuRowView *view = [[SeeMenuRowView alloc] initWithFrame:frame];
        NSString *text = @(row->label);
        NSString *note = row->note ? @(row->note) : @"";
        NSString *symbol = row->symbol ? @(row->symbol) : nil;
        view.rowId = row->id ? @(row->id) : nil;
        switch (row->kind) {
            case SeeRowLatest: fill_latest(view, text, note); break;
            case SeeRowRecent: fill_recent(view, text, note, symbol); break;
            case SeeRowHint: {
                NSTextField *hint = hint_field(text);
                hint.frame = NSMakeRect(kTextLeft, (h - kCaptionHeight) / 2,
                                        NSWidth(frame) - kTextLeft - kTextRight, kCaptionHeight);
                [view addSubview:hint];
                break;
            }
            default: fill_item(view, text, symbol);
        }
        if (view.rowId) {
            view.accessibilityElement = YES;
            view.accessibilityRole = NSAccessibilityButtonRole;
            view.accessibilityLabel =
                note.length ? [NSString stringWithFormat:@"%@, %@", text, note] : text;
        }
        [gBody addSubview:view];
    }
    return height;
}

static void stop_monitors(void) {
    if (gGlobalMonitor) {
        [NSEvent removeMonitor:gGlobalMonitor];
        gGlobalMonitor = nil;
    }
    if (gLocalMonitor) {
        [NSEvent removeMonitor:gLocalMonitor];
        gLocalMonitor = nil;
    }
}

static NSTimeInterval gHiddenAt = 0;

void see_menu_hide(void) {
    stop_monitors();
    gHiddenAt = NSDate.timeIntervalSinceReferenceDate;
    [gPanel orderOut:nil];
}

/// Whether the pointer is over the panel. Which window a click is delivered to
/// depends on routing the panel cannot see, and a redraw under the cursor is
/// enough to get that wrong. The rectangle is not in doubt.
static BOOL pointer_over_panel(void) {
    return gPanel != nil && gPanel.isVisible &&
           NSPointInRect(NSEvent.mouseLocation, gPanel.frame);
}

static void start_monitors(void) {
    stop_monitors();
    NSEventMask mask = NSEventMaskLeftMouseDown | NSEventMaskRightMouseDown | NSEventMaskOtherMouseDown;
    gGlobalMonitor = [NSEvent addGlobalMonitorForEventsMatchingMask:mask
                                                            handler:^(NSEvent *__unused event) {
                                                              if (!pointer_over_panel()) see_menu_hide();
                                                            }];
    gLocalMonitor = [NSEvent addLocalMonitorForEventsMatchingMask:mask
                                                          handler:^NSEvent *(NSEvent *event) {
                                                            if (event.window != gPanel && !pointer_over_panel()) {
                                                              see_menu_hide();
                                                            }
                                                            return event;
                                                          }];
}

int see_menu_is_open(void) {
    return gPanel != nil && gPanel.isVisible ? 1 : 0;
}

void see_menu_set_callback(SeeMenuPick pick) {
    gPick = pick;
}

static void ensure_panel(void) {
    if (gPanel) return;

    NSRect frame = NSMakeRect(0, 0, kPanelWidth, 1);
    gPanel = [[SeeMenuPanel alloc]
        initWithContentRect:frame
                  styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
                    backing:NSBackingStoreBuffered
                      defer:NO];
    gPanel.floatingPanel = YES;
    gPanel.becomesKeyOnlyIfNeeded = YES;
    gPanel.hidesOnDeactivate = NO;
    gPanel.opaque = NO;
    gPanel.backgroundColor = NSColor.clearColor;
    gPanel.hasShadow = YES;
    gPanel.level = NSPopUpMenuWindowLevel;
    gPanel.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
                                NSWindowCollectionBehaviorFullScreenAuxiliary |
                                NSWindowCollectionBehaviorIgnoresCycle;
    gPanel.animationBehavior = NSWindowAnimationBehaviorUtilityWindow;

    gBody = [[NSView alloc] initWithFrame:frame];
    if (@available(macOS 26.0, *)) {
        NSGlassEffectView *glass = [[NSGlassEffectView alloc] initWithFrame:frame];
        glass.cornerRadius = kCornerRadius;
        glass.style = NSGlassEffectViewStyleRegular;
#if defined(__MAC_27_0)
        if (@available(macOS 27.0, *)) {
            glass.effectIsInteractive = YES;
        }
#endif
        glass.contentView = gBody;
        gShell = glass;
    } else {
        NSVisualEffectView *blur = [[NSVisualEffectView alloc] initWithFrame:frame];
        blur.material = NSVisualEffectMaterialMenu;
        blur.blendingMode = NSVisualEffectBlendingModeBehindWindow;
        blur.state = NSVisualEffectStateActive;
        blur.wantsLayer = YES;
        blur.layer.cornerRadius = kCornerRadius;
        blur.layer.masksToBounds = YES;
        [blur addSubview:gBody];
        gShell = blur;
    }
    gPanel.contentView = gShell;
}

/// Redraws an open panel in place, with its top edge held under the menu bar.
void see_menu_update(const SeeMenuRow *rows, int count) {
    if (!gPanel || !gPanel.isVisible || gMenuOpen) return;
    NSRect frame = gPanel.frame;
    CGFloat height = fill_body(rows, count);
    [gPanel setContentSize:NSMakeSize(kPanelWidth, height)];
    [gPanel setFrameOrigin:NSMakePoint(NSMinX(frame), NSMaxY(frame) - height)];
}

void see_menu_show(const SeeMenuRow *rows, int count) {
    ensure_panel();
    CGFloat height = fill_body(rows, count);
    [gPanel setContentSize:NSMakeSize(kPanelWidth, height)];

    NSPoint mouse = NSEvent.mouseLocation;
    NSScreen *screen = NSScreen.mainScreen;
    for (NSScreen *candidate in NSScreen.screens) {
        if (NSPointInRect(mouse, candidate.frame)) {
            screen = candidate;
            break;
        }
    }
    NSRect visible = screen.visibleFrame;
    CGFloat x = mouse.x - kPanelWidth / 2;
    x = MAX(NSMinX(visible) + 8, MIN(x, NSMaxX(visible) - kPanelWidth - 8));
    CGFloat top = NSMaxY(visible) - kMenuBarGap;
    [gPanel setFrameOrigin:NSMakePoint(x, top - height)];

    [gPanel orderFrontRegardless];
    start_monitors();
}

// Clicking the menu-bar icon while the panel is open reaches the dismissal
// monitor first, so by the time the icon's own handler runs the panel is
// already gone. The window after a dismissal is where that second signal
// lands, and swallowing it is what makes the icon read as a toggle.
void see_menu_toggle(const SeeMenuRow *rows, int count) {
    if (see_menu_is_open()) {
        see_menu_hide();
        return;
    }
    if (NSDate.timeIntervalSinceReferenceDate - gHiddenAt < 0.2) return;
    see_menu_show(rows, count);
}
