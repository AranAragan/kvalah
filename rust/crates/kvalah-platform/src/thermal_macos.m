#import <Foundation/Foundation.h>

// Background lab work is deferrable. Unknown future states must not grant it.
int kvalah_thermal_state(void) {
    @autoreleasepool {
        NSProcessInfo *info = [NSProcessInfo processInfo];
        if (!info) return -1;
        switch (info.thermalState) {
            case NSProcessInfoThermalStateNominal: return 0;
            case NSProcessInfoThermalStateFair: return 1;
            case NSProcessInfoThermalStateSerious: return 2;
            case NSProcessInfoThermalStateCritical: return 3;
            default: return -1;
        }
    }
}
