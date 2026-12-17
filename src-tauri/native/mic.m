// What a microphone is connected through, which cpal does not report.
#import <CoreAudio/CoreAudio.h>
#import <Foundation/Foundation.h>

/// The `kAudioDeviceTransportType` of the device with this UID, or 0.
unsigned int see_mic_transport(const char *uid) {
    AudioObjectPropertyAddress address = {kAudioHardwarePropertyTranslateUIDToDevice,
                                          kAudioObjectPropertyScopeGlobal,
                                          kAudioObjectPropertyElementMain};
    CFStringRef name = CFStringCreateWithCString(NULL, uid, kCFStringEncodingUTF8);
    if (!name) return 0;
    AudioDeviceID device = kAudioObjectUnknown;
    UInt32 size = sizeof(device);
    OSStatus status = AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, sizeof(name),
                                                 &name, &size, &device);
    CFRelease(name);
    if (status != noErr || device == kAudioObjectUnknown) return 0;
    UInt32 transport = 0;
    size = sizeof(transport);
    address.mSelector = kAudioDevicePropertyTransportType;
    status = AudioObjectGetPropertyData(device, &address, 0, NULL, &size, &transport);
    return status == noErr ? transport : 0;
}
