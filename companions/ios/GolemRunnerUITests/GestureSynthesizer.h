#import <Foundation/Foundation.h>

NS_ASSUME_NONNULL_BEGIN

/// Synthesizes multi-touch gestures using private XCTest APIs.
/// Each finger is a dictionary with:
///   - "points": NSArray of NSArray<NSNumber *> pairs [[x, y], [x, y], ...]
///   - "duration": NSNumber (seconds)
@interface GestureSynthesizer : NSObject

+ (BOOL)synthesizeFingers:(NSArray<NSDictionary *> *)fingers
                    error:(NSError *_Nullable *_Nullable)error;

/// Types `text` into whatever holds keyboard focus on the device, in any
/// process: keystrokes are synthesized at the device, not sent to one app.
+ (BOOL)typeText:(NSString *)text error:(NSError *_Nullable *_Nullable)error;

@end

NS_ASSUME_NONNULL_END
