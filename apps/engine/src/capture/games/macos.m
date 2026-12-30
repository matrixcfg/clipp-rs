#import <Cocoa/Cocoa.h>

// Read binary and XML plists without loading code from the running game.
int clipp_game_metadata(const void *bytes, size_t count, const char *executable,
                        char *title, size_t capacity) {
    @autoreleasepool {
        NSData *data = [NSData dataWithBytesNoCopy:(void *)bytes length:count freeWhenDone:NO];
        NSDictionary *info = [NSPropertyListSerialization propertyListWithData:data
                                 options:NSPropertyListImmutable format:NULL error:NULL];
        if (![info isKindOfClass:NSDictionary.class] ||
            ![info[@"CFBundleExecutable"] isEqual:[NSString stringWithUTF8String:executable]])
            return 0;
        NSString *name = info[@"CFBundleDisplayName"];
        if (![name isKindOfClass:NSString.class]) name = info[@"CFBundleName"];
        if ([name isKindOfClass:NSString.class] && name.length && name.length <= 256) {
            if (![name getCString:title maxLength:capacity encoding:NSUTF8StringEncoding])
                title[0] = 0;
        }
        NSString *kind = info[@"LSApplicationCategoryType"];
        if ([kind isKindOfClass:NSString.class] && [kind hasPrefix:@"public.app-category."] &&
            ([kind isEqual:@"public.app-category.games"] || [kind hasSuffix:@"-games"])) return 2;
        return 1;
    }
}

bool clipp_game_icon(const char *path, const char *output) {
    @autoreleasepool {
        NSImage *image = [NSWorkspace.sharedWorkspace iconForFile:[NSString stringWithUTF8String:path]];
        NSBitmapImageRep *bitmap = [[NSBitmapImageRep alloc] initWithBitmapDataPlanes:NULL
            pixelsWide:128 pixelsHigh:128 bitsPerSample:8 samplesPerPixel:4 hasAlpha:YES
            isPlanar:NO colorSpaceName:NSDeviceRGBColorSpace bytesPerRow:0 bitsPerPixel:0];
        NSGraphicsContext *context = [NSGraphicsContext graphicsContextWithBitmapImageRep:bitmap];
        if (!context || !image) return false;
        [NSGraphicsContext saveGraphicsState];
        NSGraphicsContext.currentContext = context;
        [image drawInRect:NSMakeRect(0, 0, 128, 128) fromRect:NSZeroRect
                operation:NSCompositingOperationCopy fraction:1.0];
        [NSGraphicsContext restoreGraphicsState];
        NSData *png = [bitmap representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
        return [png writeToFile:[NSString stringWithUTF8String:output] atomically:NO];
    }
}
