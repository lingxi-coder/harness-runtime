#pragma once
#import <Foundation/Foundation.h>

// The app and its Broadcast extension use the same exportable App Group
// directory. Device diagnostics may only transfer Documents/Library/tmp.
NS_INLINE NSURL * _Nullable LXWebRTCSharedDiagnosticsDirectory(void) {
    NSURL *root = [NSFileManager.defaultManager containerURLForSecurityApplicationGroupIdentifier:@"group.com.lingxi.code"];
    if (!root) return nil;
    NSURL *directory = [root URLByAppendingPathComponent:@"Documents" isDirectory:YES];
    if (![NSFileManager.defaultManager createDirectoryAtURL:directory withIntermediateDirectories:YES attributes:nil error:nil]) return nil;
    return directory;
}
