#import <Foundation/Foundation.h>
#import <Security/Security.h>

// Keep the app's designated requirement across Developer ID certificate
// renewals. An ad hoc requirement contains the hash of one specific build,
// so only that case relies on the signed release's identity instead.
static OSStatus openApplication(const char *path, SecStaticCodeRef *app, bool *adHoc) {
    NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:YES relativeToURL:nil];
    OSStatus status = SecStaticCodeCreateWithPath((__bridge CFURLRef)url, kSecCSDefaultFlags, app);
    if (status != errSecSuccess) return status;
    status = SecStaticCodeCheckValidity(*app, kSecCSCheckAllArchitectures | kSecCSCheckNestedCode |
                                       kSecCSStrictValidate, NULL);
    if (status != errSecSuccess) return status;

    CFDictionaryRef data = NULL;
    status = SecCodeCopySigningInformation(*app, kSecCSDefaultFlags, &data);
    if (status != errSecSuccess) return status;
    NSDictionary *info = CFBridgingRelease(data);
    NSString *identifier = info[(__bridge NSString *)kSecCodeInfoIdentifier];
    NSNumber *flags = info[(__bridge NSString *)kSecCodeInfoFlags];
    if (![identifier isEqualToString:@"com.github.ohne-b.clipp-rs"] || !flags)
        return errSecCSReqFailed;
    if (adHoc) *adHoc = (flags.unsignedIntValue & kSecCodeSignatureAdhoc) != 0;
    return errSecSuccess;
}

OSStatus clipp_verify_update_identity(const char *installed, const char *replacement) {
    @autoreleasepool {
        SecStaticCodeRef previous = NULL, next = NULL;
        SecRequirementRef requirement = NULL;
        bool adHoc = false;
        OSStatus status = openApplication(installed, &previous, &adHoc);
        if (status == errSecSuccess) status = openApplication(replacement, &next, NULL);
        if (status == errSecSuccess && !adHoc) {
            status = SecCodeCopyDesignatedRequirement(previous, kSecCSDefaultFlags, &requirement);
            if (status == errSecSuccess)
                status = SecStaticCodeCheckValidity(next, kSecCSCheckAllArchitectures, requirement);
        }
        if (requirement) CFRelease(requirement);
        if (next) CFRelease(next);
        if (previous) CFRelease(previous);
        return status;
    }
}
