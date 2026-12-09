#import "SnapshotHelper.h"
#import <objc/runtime.h>
#import <objc/message.h>

// XCUIApplicationProcess's idle waits, replaced once so that
// `withoutQuiescence:` can switch them off around one call. Only
// `withoutQuiescence:` sets the flag, on the main thread, where XCUI runs.
static BOOL gSkipQuiescence = NO;
static IMP gWaitIdlePre = NULL;
static IMP gWaitIdleActivityPre = NULL;

static void golemWaitIdlePre(id self, SEL _cmd, BOOL idle, BOOL pre) {
    if (gSkipQuiescence) {
        return;
    }
    ((void (*)(id, SEL, BOOL, BOOL))gWaitIdlePre)(self, _cmd, idle, pre);
}

static void golemWaitIdleActivityPre(id self, SEL _cmd, BOOL idle, BOOL activity, BOOL pre) {
    if (gSkipQuiescence) {
        return;
    }
    ((void (*)(id, SEL, BOOL, BOOL, BOOL))gWaitIdleActivityPre)(self, _cmd, idle, activity, pre);
}

// Replaces `name` on `cls` with `imp` only when its type encoding is
// `types`, the signature the replacement is written for: a mismatched
// argument type crashes the runner at the next XCUI event. Returns the
// original, or NULL when left alone.
static IMP replaceMethod(Class cls, NSString *name, const char *types, IMP imp) {
    Method m = class_getInstanceMethod(cls, NSSelectorFromString(name));
    if (!m || strcmp(method_getTypeEncoding(m), types) != 0) {
        return NULL;
    }
    return method_setImplementation(m, imp);
}

@implementation SnapshotHelper

+ (void)withoutQuiescence:(void (^)(void))block {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        Class cls = NSClassFromString(@"XCUIApplicationProcess");
        if (!cls) {
            return;
        }
        gWaitIdlePre = replaceMethod(
            cls, @"waitForQuiescenceIncludingAnimationsIdle:isPreEvent:", "v24@0:8B16B20",
            (IMP)golemWaitIdlePre);
        gWaitIdleActivityPre = replaceMethod(
            cls, @"waitForQuiescenceIncludingAnimationsIdle:usingActivity:isPreEvent:",
            "v28@0:8B16B20B24", (IMP)golemWaitIdleActivityPre);
    });
    gSkipQuiescence = YES;
    @try {
        block();
    } @finally {
        gSkipQuiescence = NO;
    }
}

+ (CGRect)visibleFrameOf:(id)snapshot {
    SEL sel = NSSelectorFromString(@"visibleFrame");
    if (![snapshot respondsToSelector:sel]) {
        return CGRectNull;
    }
    // visibleFrame returns a CGRect struct — use objc_msgSend_stret on arm64
    // or the typed function pointer approach to avoid ABI issues.
    typedef CGRect (*VisibleFrameIMP)(id, SEL);
    VisibleFrameIMP imp = (VisibleFrameIMP)[snapshot methodForSelector:sel];
    if (!imp) {
        return CGRectNull;
    }
    @try {
        return imp(snapshot, sel);
    } @catch (NSException *e) {
        return CGRectNull;
    }
}

+ (BOOL)catchNSException:(void (^)(void))block
         exception:(NSException * _Nullable * _Nullable)outException {
    @try {
        block();
        return YES;
    } @catch (NSException *e) {
        if (outException) {
            *outException = e;
        }
        return NO;
    }
}

@end
