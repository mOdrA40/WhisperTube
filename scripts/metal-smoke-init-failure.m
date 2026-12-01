#import <Metal/Metal.h>
#import <objc/runtime.h>

// Loaded only for the negative smoke case. Keep the real device and make the
// queue allocation fail so the shipping binary reports its own init error.
static id<MTLCommandQueue> fail_command_queue(id device, SEL selector) {
    (void)device;
    (void)selector;
    return nil;
}

static id<MTLDevice> device_without_command_queue(void) {
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    if (device != nil) {
        SEL selector = @selector(newCommandQueue);
        Class type = object_getClass(device);
        Method method = class_getInstanceMethod(type, selector);
        if (method != NULL) {
            class_replaceMethod(type, selector, (IMP)fail_command_queue, method_getTypeEncoding(method));
        }
    }
    return device;
}

__attribute__((used, section("__DATA,__interpose")))
static const struct {
    id<MTLDevice> (*replacement)(void);
    id<MTLDevice> (*original)(void);
} metal_device_interpose = {device_without_command_queue, MTLCreateSystemDefaultDevice};
