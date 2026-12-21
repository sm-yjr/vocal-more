// SPDX-License-Identifier: GPL-3.0-only

#import <Accelerate/Accelerate.h>
#import <AVFoundation/AVFoundation.h>
#import <Foundation/Foundation.h>
#import <CoreAudio/CoreAudio.h>
#import <AudioToolbox/AudioToolbox.h>
#import <objc/runtime.h>

#include <algorithm>
#include <atomic>
#include <bit>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdint>
#include <cstddef>
#include <cstdio>
#include <cstring>
#include <dispatch/dispatch.h>
#include <memory>
#include <mutex>
#include <new>
#include <optional>
#include <stdexcept>
#include <thread>
#include <utility>
#include <vector>

#include "vocal_more_audio.h"

namespace {

constexpr uint32_t kABIVersion = 2;
constexpr uint32_t kMinimumQueueBlocks = 4;
constexpr uint32_t kMaximumQueueBlocks = 256;
constexpr uint32_t kMaximumBlockFrames = 16384;
constexpr int32_t kMinimumSampleRate = 8000;
constexpr int32_t kMaximumSampleRate = 384000;
constexpr uint32_t kMaximumNativeBufferFrames = 65536;

constexpr uint32_t kMaximumDownmixChannels = 4;

// Match AudioRecorder._coherent_array_downmix without Python/NumPy ownership.
void coherent_downmix(const float *const *source, uint32_t channels,
                      uint32_t frames, float *destination, double *scratch) noexcept {
    if (channels == 1) {
        std::memcpy(destination, source[0], frames * sizeof(float));
        return;
    }
    double energy[kMaximumDownmixChannels] = {};
    double correlation[kMaximumDownmixChannels][kMaximumDownmixChannels] = {};
    for (uint32_t c = 0; c < channels; ++c) {
        double *centered = scratch + c * frames;
        vDSP_vspdp(source[c], 1, centered, 1, frames);
        double mean = 0;
        vDSP_meanvD(centered, 1, &mean, frames);
        mean = -mean;
        vDSP_vsaddD(centered, 1, &mean, centered, 1, frames);
        double sum_squares = 0;
        vDSP_dotprD(centered, 1, centered, 1, &sum_squares, frames);
        energy[c] = std::sqrt(sum_squares);
    }
    for (uint32_t c = 0; c < channels; ++c) {
        correlation[c][c] = energy[c] * energy[c] > 1e-12 ? 1.0 : 0.0;
        for (uint32_t d = c + 1; d < channels; ++d) {
            const double denominator = energy[c] * energy[d];
            if (denominator > 1e-12) {
                double covariance = 0;
                vDSP_dotprD(scratch + c * frames, 1, scratch + d * frames, 1,
                            &covariance, frames);
                correlation[c][d] = correlation[d][c] = covariance / denominator;
            }
        }
    }
    uint32_t reference = 0, anchor = channels;
    double best = -1;
    for (uint32_t c = 0; c < channels; ++c) {
        if (anchor == channels && energy[c] > 1e-7) anchor = c;
        double score = 0;
        for (uint32_t d = 0; d < channels; ++d) score += std::abs(correlation[c][d]);
        if (score > best) { best = score; reference = c; }
    }
    double weights[kMaximumDownmixChannels] = {};
    uint32_t count = 0;
    for (uint32_t c = 0; c < channels; ++c) {
        if (anchor == channels || c == reference ||
            (energy[c] > 1e-7 && std::abs(correlation[reference][c]) >= 0.15)) {
            weights[c] = correlation[reference][c] < 0 ? -1.0 : 1.0;
            ++count;
        }
    }
    const double sign = anchor < channels && correlation[reference][anchor] < 0 ? -1 : 1;
    double *mixed = scratch + frames;
    vDSP_vclrD(mixed, 1, frames);
    for (uint32_t c = 0; c < channels; ++c) {
        if (weights[c] == 0) continue;
        vDSP_vspdp(source[c], 1, scratch, 1, frames);
        vDSP_vsmaD(scratch, 1, &weights[c], mixed, 1, mixed, 1, frames);
    }
    const double scale = sign / count;
    vDSP_vsmulD(mixed, 1, &scale, mixed, 1, frames);
    vDSP_vdpsp(mixed, 1, destination, 1, frames);
}

constexpr AudioObjectPropertyAddress kRouteProperties[] = {
    {kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal,
     kAudioObjectPropertyElementMain},
    {kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal,
     kAudioObjectPropertyElementMain},
};

class RouteListener {
public:
    RouteListener() {
        const auto epoch = epoch_;
        block_ = ^(UInt32, const AudioObjectPropertyAddress *) {
            epoch->fetch_add(1, std::memory_order_release);
        };
        for (const auto &property : kRouteProperties) {
            if (AudioObjectAddPropertyListenerBlock(
                    kAudioObjectSystemObject, &property, queue_, block_) != noErr) {
                unregister();
                break;
            }
            ++registered_;
        }
    }

    ~RouteListener() { unregister(); }

    uint64_t epoch() const noexcept {
        return registered_ == std::size(kRouteProperties)
            ? epoch_->load(std::memory_order_acquire) : 0;
    }

private:
    void unregister() noexcept {
        while (registered_ > 0) {
            AudioObjectRemovePropertyListenerBlock(
                kAudioObjectSystemObject, &kRouteProperties[--registered_], queue_, block_);
        }
        dispatch_sync(queue_, ^{});
    }

    std::shared_ptr<std::atomic<uint64_t>> epoch_ =
        std::make_shared<std::atomic<uint64_t>>(1);
    dispatch_queue_t queue_ = dispatch_queue_create("com.vocal-more.audio.routes", DISPATCH_QUEUE_SERIAL);
    AudioObjectPropertyListenerBlock block_ = nil;
    size_t registered_ = 0;
};

AudioDeviceID default_input_device() noexcept {
    AudioDeviceID device = kAudioObjectUnknown;
    UInt32 bytes = sizeof(device);
    if (AudioObjectGetPropertyData(
            kAudioObjectSystemObject, &kRouteProperties[0], 0, nullptr, &bytes, &device) != noErr) {
        return kAudioObjectUnknown;
    }
    return device;
}

UInt32 input_channel_count(AudioDeviceID device) {
    const AudioObjectPropertyAddress property = {
        kAudioDevicePropertyStreamConfiguration, kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyElementMain
    };
    UInt32 bytes = 0;
    if (AudioObjectGetPropertyDataSize(device, &property, 0, nullptr, &bytes) != noErr ||
        bytes < sizeof(AudioBufferList)) return 0;
    // Most input devices report one or two buffers; use the heap for larger arrays.
    constexpr size_t alignment = sizeof(std::max_align_t);
    std::max_align_t local[8];
    std::vector<std::max_align_t> extra;
    if (bytes > sizeof(local)) extra.resize((bytes + alignment - 1) / alignment);
    auto *buffers = reinterpret_cast<AudioBufferList *>(extra.empty() ? local : extra.data());
    if (AudioObjectGetPropertyData(device, &property, 0, nullptr, &bytes, buffers) != noErr) return 0;
    UInt32 channels = 0;
    for (UInt32 i = 0; i < buffers->mNumberBuffers; ++i) channels += buffers->mBuffers[i].mNumberChannels;
    return channels;
}

NSString *device_string(AudioDeviceID device, AudioObjectPropertySelector selector) {
    const AudioObjectPropertyAddress property = {
        selector, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain
    };
    CFStringRef value = nullptr;
    UInt32 size = sizeof(value);
    if (AudioObjectGetPropertyData(device, &property, 0, nullptr, &size, &value) != noErr) return nil;
    return CFBridgingRelease(value);
}

UInt32 device_transport_type(AudioDeviceID device) noexcept {
    if (device == kAudioObjectUnknown) return kAudioDeviceTransportTypeUnknown;
    UInt32 transport = kAudioDeviceTransportTypeUnknown;
    UInt32 bytes = sizeof(transport);
    const AudioObjectPropertyAddress prop = {
        kAudioDevicePropertyTransportType,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(device, &prop, 0, nullptr, &bytes, &transport) != noErr) {
        return kAudioDeviceTransportTypeUnknown;
    }
    return transport;
}

NSString *device_transport_name(UInt32 transport) noexcept {
    switch (transport) {
        case kAudioDeviceTransportTypeBuiltIn:
            return @"built_in";
        case kAudioDeviceTransportTypeUSB:
            return @"usb";
        case kAudioDeviceTransportTypeBluetooth:
        case kAudioDeviceTransportTypeBluetoothLE:
            return @"bluetooth";
        case kAudioDeviceTransportTypeThunderbolt:
            return @"thunderbolt";
        case kAudioDeviceTransportTypeDisplayPort:
            return @"displayport";
        case kAudioDeviceTransportTypeHDMI:
            return @"hdmi";
        case kAudioDeviceTransportTypePCI:
            return @"pci";
        case kAudioDeviceTransportTypeFireWire:
            return @"firewire";
        case kAudioDeviceTransportTypeAVB:
            return @"avb";
        case kAudioDeviceTransportTypeVirtual:
            return @"virtual";
        case kAudioDeviceTransportTypeAggregate:
            return @"aggregate";
        default:
            return @"unknown";
    }
}

std::optional<float> device_input_volume(AudioDeviceID device) noexcept {
    if (device == kAudioObjectUnknown) return std::nullopt;
    const AudioObjectPropertyAddress candidates[] = {
        {kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
         kAudioObjectPropertyScopeInput,
         kAudioObjectPropertyElementMain},
        {kAudioDevicePropertyVolumeScalar,
         kAudioObjectPropertyScopeInput,
         kAudioObjectPropertyElementMain},
        {kAudioDevicePropertyVolumeScalar,
         kAudioObjectPropertyScopeInput,
         1},
    };
    for (const auto &prop : candidates) {
        if (!AudioObjectHasProperty(device, &prop)) continue;
        Float32 volume = 0.0F;
        UInt32 bytes = sizeof(volume);
        if (AudioObjectGetPropertyData(device, &prop, 0, nullptr, &bytes, &volume) == noErr &&
            std::isfinite(volume)) {
            return std::clamp(static_cast<float>(volume), 0.0F, 1.0F);
        }
    }
    return std::nullopt;
}

std::optional<bool> device_input_muted(AudioDeviceID device) noexcept {
    if (device == kAudioObjectUnknown) return std::nullopt;
    const AudioObjectPropertyAddress candidates[] = {
        {kAudioDevicePropertyMute,
         kAudioObjectPropertyScopeInput,
         kAudioObjectPropertyElementMain},
        {kAudioDevicePropertyMute,
         kAudioObjectPropertyScopeInput,
         1},
    };
    for (const auto &prop : candidates) {
        if (!AudioObjectHasProperty(device, &prop)) continue;
        UInt32 muted = 0;
        UInt32 bytes = sizeof(muted);
        if (AudioObjectGetPropertyData(device, &prop, 0, nullptr, &bytes, &muted) == noErr) {
            return muted != 0;
        }
    }
    return std::nullopt;
}

NSArray<NSDictionary *> *input_devices() {
    AudioObjectPropertyAddress address = {
        kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    UInt32 bytes = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &address, 0, nullptr, &bytes) != noErr)
        throw std::runtime_error("Cannot enumerate Core Audio devices");
    if (bytes == 0) return @[];
    std::vector<AudioDeviceID> devices(bytes / sizeof(AudioDeviceID));
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, 0, nullptr, &bytes, devices.data()) != noErr)
        throw std::runtime_error("Cannot read Core Audio devices");
    devices.resize(bytes / sizeof(AudioDeviceID));
    const AudioDeviceID default_device = default_input_device();
    NSMutableArray *result = [NSMutableArray array];
    for (AudioDeviceID device : devices) {
        const UInt32 channels = input_channel_count(device);
        if (channels == 0) continue;
        NSMutableDictionary *entry = [@{
            @"index": @(device),
            @"name": device_string(device, kAudioObjectPropertyName) ?: @"",
            @"uid": device_string(device, kAudioDevicePropertyDeviceUID) ?: @"",
            @"is_default": @(device == default_device),
            @"max_input_channels": @(channels),
            @"manufacturer": device_string(device, kAudioObjectPropertyManufacturer) ?: @"",
            @"transport": device_transport_name(device_transport_type(device)),
        } mutableCopy];
        if (const auto volume = device_input_volume(device)) {
            entry[@"input_volume"] = @(*volume);
        }
        if (const auto muted = device_input_muted(device)) {
            entry[@"input_muted"] = @(*muted);
        }
        [result addObject:entry];
    }
    return result;
}

bool device_is_alive(AudioDeviceID device) noexcept {
    if (device == kAudioObjectUnknown) return false;
    UInt32 alive = 0;
    UInt32 bytes = sizeof(alive);
    const AudioObjectPropertyAddress prop = {
        kAudioDevicePropertyDeviceIsAlive,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    return AudioObjectGetPropertyData(device, &prop, 0, nullptr, &bytes, &alive) == noErr && alive != 0;
}

bool device_confirmed_gone(AudioDeviceID device) noexcept {
    if (device == kAudioObjectUnknown) return true;
    UInt32 alive = 0;
    UInt32 bytes = sizeof(alive);
    const AudioObjectPropertyAddress prop = {
        kAudioDevicePropertyDeviceIsAlive,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    const OSStatus status =
        AudioObjectGetPropertyData(device, &prop, 0, nullptr, &bytes, &alive);
    if (status == kAudioHardwareBadObjectError || status == kAudioHardwareBadDeviceError) {
        return true;
    }
    return status == noErr && alive == 0;
}

uint32_t device_buffer_frame_size(AudioDeviceID device) noexcept {
    if (device == kAudioObjectUnknown) return 0;
    UInt32 frames = 0;
    UInt32 bytes = sizeof(frames);
    const AudioObjectPropertyAddress prop = {
        kAudioDevicePropertyBufferFrameSize,
        kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(device, &prop, 0, nullptr, &bytes, &frames) != noErr) {
        return 0;
    }
    return frames;
}

double device_nominal_sample_rate(AudioDeviceID device) noexcept {
    if (device == kAudioObjectUnknown) return 0.0;
    Float64 rate = 0.0;
    UInt32 bytes = sizeof(rate);
    const AudioObjectPropertyAddress prop = {
        kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(device, &prop, 0, nullptr, &bytes, &rate) != noErr) {
        return 0.0;
    }
    return static_cast<double>(rate);
}

bool is_bluetooth_transport(UInt32 transport) noexcept {
    return transport == kAudioDeviceTransportTypeBluetooth ||
        transport == kAudioDeviceTransportTypeBluetoothLE;
}

bool is_standby_eligible_transport(UInt32 transport) noexcept {
    switch (transport) {
        case kAudioDeviceTransportTypeBuiltIn:
        case kAudioDeviceTransportTypeUSB:
        case kAudioDeviceTransportTypeThunderbolt:
        case kAudioDeviceTransportTypeDisplayPort:
        case kAudioDeviceTransportTypeHDMI:
        case kAudioDeviceTransportTypePCI:
        case kAudioDeviceTransportTypeFireWire:
        case kAudioDeviceTransportTypeAVB:
            return true;
        default:
            return false;
    }
}

bool resolve_input_device(
    NSString *requested,
    AudioDeviceID &out_device,
    bool &out_explicit
) {
    out_device = kAudioObjectUnknown;
    out_explicit = requested != nil && requested.length > 0;
    if (!out_explicit) {
        out_device = default_input_device();
        return out_device != kAudioObjectUnknown && input_channel_count(out_device) > 0;
    }
    NSArray<NSDictionary *> *devices = input_devices();
    for (NSDictionary *device in devices) {
        if ([device[@"uid"] isEqual:requested]) {
            out_device = [device[@"index"] unsignedIntValue];
            return out_device != kAudioObjectUnknown;
        }
    }
    AudioDeviceID name_match = kAudioObjectUnknown;
    size_t matches = 0;
    for (NSDictionary *device in devices) {
        if ([device[@"name"] isEqual:requested]) {
            name_match = [device[@"index"] unsignedIntValue];
            ++matches;
        }
    }
    if (matches == 1 && name_match != kAudioObjectUnknown) {
        out_device = name_match;
        return true;
    }
    return false;
}

int32_t evaluate_standby_eligibility_for_device(
    AudioDeviceID device,
    const char **out_reason
) {
    if (device == kAudioObjectUnknown || !device_is_alive(device)) {
        if (out_reason != nullptr) *out_reason = "device_unavailable";
        return 0;
    }
    const UInt32 transport = device_transport_type(device);
    if (is_bluetooth_transport(transport)) {
        if (out_reason != nullptr) *out_reason = "bluetooth_input";
        return 0;
    }
    if (!is_standby_eligible_transport(transport)) {
        if (out_reason != nullptr) *out_reason = "virtual_or_aggregate_input";
        return 0;
    }
    if (out_reason != nullptr) *out_reason = "eligible";
    return 1;
}

int32_t evaluate_standby_eligibility(
    NSString *requested,
    const char **out_reason
) {
    AudioDeviceID device = kAudioObjectUnknown;
    bool explicit_device = false;
    if (!resolve_input_device(requested, device, explicit_device)) {
        if (out_reason != nullptr) *out_reason = "device_unavailable";
        return 0;
    }
    return evaluate_standby_eligibility_for_device(device, out_reason);
}

struct HalInputFormat {
    double sample_rate = 0.0;
    uint32_t total_channels = 0;
    uint32_t first_buffer_channels = 0;
    uint32_t buffer_count = 0;
    bool interleaved = false;
    bool supported = false;
};

HalInputFormat read_hal_input_format(AudioDeviceID device, uint32_t requested_channels = 1) {
    HalInputFormat info{};
    if (device == kAudioObjectUnknown || !device_is_alive(device)) return info;
    const double nominal_rate = device_nominal_sample_rate(device);
    AudioStreamBasicDescription asbd{};
    UInt32 bytes = sizeof(asbd);
    const AudioObjectPropertyAddress fmt_prop = {
        kAudioDevicePropertyStreamFormat,
        kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyElementMain
    };
    if (AudioObjectGetPropertyData(device, &fmt_prop, 0, nullptr, &bytes, &asbd) != noErr) {
        return info;
    }
    const double rate = (std::isfinite(asbd.mSampleRate) && asbd.mSampleRate > 0.0)
        ? asbd.mSampleRate : nominal_rate;
    if (!std::isfinite(rate) || rate < kMinimumSampleRate || rate > kMaximumSampleRate) {
        return info;
    }
    const bool float32_native =
        asbd.mFormatID == kAudioFormatLinearPCM &&
        (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0 &&
        (asbd.mFormatFlags & kAudioFormatFlagIsBigEndian) == kAudioFormatFlagsNativeEndian &&
        asbd.mBitsPerChannel == 32;
    if (!float32_native) return info;

    const AudioObjectPropertyAddress cfg_prop = {
        kAudioDevicePropertyStreamConfiguration,
        kAudioObjectPropertyScopeInput,
        kAudioObjectPropertyElementMain
    };
    UInt32 cfg_bytes = 0;
    if (AudioObjectGetPropertyDataSize(device, &cfg_prop, 0, nullptr, &cfg_bytes) != noErr ||
        cfg_bytes < sizeof(AudioBufferList)) {
        return info;
    }
    constexpr size_t alignment = sizeof(std::max_align_t);
    std::max_align_t local[8];
    std::vector<std::max_align_t> extra;
    if (cfg_bytes > sizeof(local)) extra.resize((cfg_bytes + alignment - 1) / alignment);
    auto *buffers = reinterpret_cast<AudioBufferList *>(extra.empty() ? local : extra.data());
    if (AudioObjectGetPropertyData(device, &cfg_prop, 0, nullptr, &cfg_bytes, buffers) != noErr) {
        return info;
    }
    uint32_t total = 0;
    for (UInt32 i = 0; i < buffers->mNumberBuffers; ++i) {
        total += buffers->mBuffers[i].mNumberChannels;
    }
    if (total == 0 || buffers->mNumberBuffers == 0) return info;
    const uint32_t want_channels = std::min(std::max<uint32_t>(1, requested_channels), total);
    const uint32_t first_ch = buffers->mBuffers[0].mNumberChannels;
    const bool non_interleaved_flag = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    bool pure_planar_for_want = buffers->mNumberBuffers >= want_channels;
    if (pure_planar_for_want) {
        for (uint32_t i = 0; i < want_channels; ++i) {
            if (buffers->mBuffers[i].mNumberChannels != 1) {
                pure_planar_for_want = false;
                break;
            }
        }
    }
    const bool first_buf_interleaved = !non_interleaved_flag && first_ch >= want_channels;
    if (!pure_planar_for_want && !first_buf_interleaved) {
        // Hybrid multi-buffer layout (e.g. two stereo buffers for 3 requested
        // channels): fall back cleanly to AVAudioEngine rather than dropping.
        return info;
    }
    info.sample_rate = rate;
    info.total_channels = total;
    info.first_buffer_channels = first_ch;
    info.buffer_count = buffers->mNumberBuffers;
    info.interleaved = !pure_planar_for_want && first_buf_interleaved;
    info.supported = true;
    return info;
}

uint64_t monotonic_now_ns() noexcept {
    return static_cast<uint64_t>(
        std::chrono::duration_cast<std::chrono::nanoseconds>(
            std::chrono::steady_clock::now().time_since_epoch()
        ).count()
    );
}

void write_error(char *buffer, size_t capacity, const char *message) noexcept {
    if (buffer == nullptr || capacity == 0) {
        return;
    }
    std::snprintf(buffer, capacity, "%s", message == nullptr ? "" : message);
}

void write_error(char *buffer, size_t capacity, NSString *message) noexcept {
    write_error(buffer, capacity, message.UTF8String);
}

template <typename Callable>
int32_t run_abi_guarded(
    Callable &&callable,
    char *error_buffer,
    size_t error_capacity
) noexcept {
    try {
        @try {
            return callable();
        } @catch (NSException *exception) {
            write_error(
                error_buffer,
                error_capacity,
                exception.reason ?: @"Unknown Objective-C exception"
            );
            return -1;
        }
    } catch (const std::exception &exception) {
        write_error(error_buffer, error_capacity, exception.what());
    } catch (...) {
        write_error(error_buffer, error_capacity, "Unknown native C++ exception");
    }
    return -1;
}

struct PCMSlot {
    uint32_t frames = 0;
    float rms = 0.0F;
};

struct WakeState {
    dispatch_semaphore_t semaphore = dispatch_semaphore_create(0);
    std::atomic<bool> pending{false};
    std::atomic<uint64_t> last_tap_ns{0};

    void signal() noexcept {
        if (!pending.exchange(true, std::memory_order_acq_rel)) {
            dispatch_semaphore_signal(semaphore);
        }
    }
};

struct ConfigurationChange {
    std::atomic<bool> changed{false};
    std::atomic<uint32_t> discontinuities{0};
};

template <typename Slot, typename Sample>
class SPSCQueueBase {
public:
    enum class ReadState { Data, Timeout, End, DestinationTooSmall };

    SPSCQueueBase(uint32_t blocks, uint32_t frames_per_slot)
        : capacity_(blocks), slots_(blocks),
          samples_(static_cast<size_t>(blocks) * frames_per_slot),
          frames_per_slot_(frames_per_slot) {}

    SPSCQueueBase(const SPSCQueueBase &) = delete;
    SPSCQueueBase &operator=(const SPSCQueueBase &) = delete;

    uint64_t dropped() const noexcept {
        return dropped_.load(std::memory_order_relaxed);
    }

    void end() noexcept {
        ended_.store(true, std::memory_order_release);
    }

    // Called only after both the producer and consumer have stopped.
    void reset() noexcept {
        write_.store(0, std::memory_order_relaxed);
        read_.store(0, std::memory_order_relaxed);
        dropped_.store(0, std::memory_order_relaxed);
        ended_.store(false, std::memory_order_relaxed);
    }

protected:
    Sample *samples(uint64_t position) noexcept {
        return samples_.data() + (position % capacity_) * frames_per_slot_;
    }

    bool reserve_write(uint64_t &write_position, Slot *&slot) noexcept {
        write_position = write_.load(std::memory_order_relaxed);
        const uint64_t read_position = read_.load(std::memory_order_acquire);
        if (write_position - read_position >= capacity_) {
            return false;
        }
        slot = &slots_[write_position % capacity_];
        return true;
    }

    void record_drop() noexcept {
        dropped_.fetch_add(1, std::memory_order_relaxed);
    }

    void publish_write(uint64_t write_position) noexcept {
        write_.store(write_position + 1, std::memory_order_release);
    }

    ReadState try_read(uint64_t &read_position, Slot *&slot) noexcept {
        read_position = read_.load(std::memory_order_relaxed);
        // Once END is visible, the following load also sees the final writes.
        const bool ended = ended_.load(std::memory_order_acquire);
        const uint64_t write_position = write_.load(std::memory_order_acquire);
        if (read_position < write_position) {
            slot = &slots_[read_position % capacity_];
            return ReadState::Data;
        }
        return ended ? ReadState::End : ReadState::Timeout;
    }

    void publish_read(uint64_t read_position) noexcept {
        read_.store(read_position + 1, std::memory_order_release);
    }

private:
    uint64_t capacity_;
    std::vector<Slot> slots_;
    std::vector<Sample> samples_;
protected:
    const uint32_t frames_per_slot_;
private:
    alignas(128) std::atomic<uint64_t> write_{0};
    alignas(128) std::atomic<uint64_t> read_{0};
    alignas(128) std::atomic<uint64_t> dropped_{0};
    std::atomic<bool> ended_{false};
};

constexpr size_t kRawRingByteBudget = 2 * 1024 * 1024;

struct RawQueueBudget {
    uint32_t frames;
    uint32_t blocks;
    uint32_t max_block_frames;
};

class RawQueue final {
public:
    enum class ReadState { Data, Timeout, End, DestinationTooSmall };

    RawQueue(uint32_t blocks, uint32_t block_frames)
        : RawQueue({blocks * block_frames, blocks, block_frames}, 1) {}

    RawQueue(RawQueueBudget budget, uint32_t channels)
        : frame_capacity_(budget.frames), max_block_frames_(budget.max_block_frames),
          channels_(channels), lengths_(budget.blocks),
          samples_(static_cast<size_t>(budget.frames) * channels) {}

    uint32_t channels() const noexcept { return channels_; }
    uint64_t dropped() const noexcept { return dropped_.load(std::memory_order_relaxed); }
    void end() noexcept { ended_.store(true, std::memory_order_release); }

#ifdef VM_AUDIO_PIPELINE_PROBE
    size_t storage_bytes() const noexcept {
        return sizeof(*this) + lengths_.capacity() * sizeof(uint32_t) + samples_.capacity() * sizeof(float);
    }
#endif

    // Called only after the producer and consumer have stopped.
    void reset() noexcept {
        written_.store(0, std::memory_order_relaxed);
        consumed_.store(0, std::memory_order_relaxed);
        read_frames_.store(0, std::memory_order_relaxed);
        write_offset_ = 0;
        dropped_.store(0, std::memory_order_relaxed);
        ended_.store(false, std::memory_order_relaxed);
        accepted.store(0, std::memory_order_relaxed);
        rejected.store(0, std::memory_order_relaxed);
    }

    bool reject(uint32_t frames) noexcept {
        // Rejection is counted as a dropped callback even if it had no frames.
        // discarded_frames is reserved for converted PCM, at the target rate.
        rejected.fetch_add(frames, std::memory_order_relaxed);
        dropped_.fetch_add(1, std::memory_order_relaxed);
        return false;
    }

    bool push(const float *source, uint32_t frames) noexcept {
        if (source == nullptr || frames == 0) return reject(frames);
        return push_channels(&source, frames);
    }

    // The ingress guard is the sole producer. Publish complete callback lengths
    // only after all planes have been copied.
    bool push_channels(const float *const *source, uint32_t frames) noexcept {
        const uint64_t position = written_.load(std::memory_order_relaxed);
        if (frames > max_block_frames_ ||
            frames + write_offset_ - read_frames_.load(std::memory_order_acquire) > frame_capacity_ ||
            position - consumed_.load(std::memory_order_acquire) >= lengths_.size()) {
            return reject(frames);
        }
        const uint32_t offset = write_offset_ % frame_capacity_;
        const uint32_t first = std::min(frames, frame_capacity_ - offset);
        for (uint32_t c = 0; c < channels_; ++c) {
            float *plane = samples_.data() + static_cast<size_t>(c) * frame_capacity_;
            std::memcpy(plane + offset, source[c], first * sizeof(float));
            if (first < frames) {
                std::memcpy(plane, source[c] + first, (frames - first) * sizeof(float));
            }
        }
        lengths_[position % lengths_.size()] = frames;
        write_offset_ += frames;
        accepted.fetch_add(frames, std::memory_order_relaxed);
        written_.store(position + 1, std::memory_order_release);
        return true;
    }

    bool push_interleaved(const float *source, uint32_t stride, uint32_t frames) noexcept {
        if (source == nullptr || frames == 0 || stride < channels_) return reject(frames);
        const uint64_t position = written_.load(std::memory_order_relaxed);
        if (frames > max_block_frames_ ||
            frames + write_offset_ - read_frames_.load(std::memory_order_acquire) > frame_capacity_ ||
            position - consumed_.load(std::memory_order_acquire) >= lengths_.size()) {
            return reject(frames);
        }
        const uint32_t offset = write_offset_ % frame_capacity_;
        const uint32_t first = std::min(frames, frame_capacity_ - offset);
        for (uint32_t c = 0; c < channels_; ++c) {
            float *plane = samples_.data() + static_cast<size_t>(c) * frame_capacity_;
            for (uint32_t i = 0; i < first; ++i) {
                plane[offset + i] = source[static_cast<size_t>(i) * stride + c];
            }
            for (uint32_t i = first; i < frames; ++i) {
                plane[i - first] = source[static_cast<size_t>(i) * stride + c];
            }
        }
        lengths_[position % lengths_.size()] = frames;
        write_offset_ += frames;
        accepted.fetch_add(frames, std::memory_order_relaxed);
        written_.store(position + 1, std::memory_order_release);
        return true;
    }

    ReadState pop(float *destination, uint32_t capacity, uint32_t &frames) noexcept {
        return pop_channels(&destination, capacity, frames);
    }

    ReadState pop_channels(float *const *destination, uint32_t capacity, uint32_t &frames) noexcept {
        const uint64_t position = consumed_.load(std::memory_order_relaxed);
        const bool ended = ended_.load(std::memory_order_acquire);
        if (position == written_.load(std::memory_order_acquire)) {
            return ended ? ReadState::End : ReadState::Timeout;
        }
        frames = lengths_[position % lengths_.size()];
        if (frames > capacity) return ReadState::DestinationTooSmall;

        const uint64_t read_frames = read_frames_.load(std::memory_order_relaxed);
        const uint32_t offset = read_frames % frame_capacity_;
        const uint32_t first = std::min(frames, frame_capacity_ - offset);
        for (uint32_t c = 0; c < channels_; ++c) {
            const float *plane = samples_.data() + static_cast<size_t>(c) * frame_capacity_;
            std::memcpy(destination[c], plane + offset, first * sizeof(float));
            if (first < frames) {
                std::memcpy(destination[c] + first, plane, (frames - first) * sizeof(float));
            }
        }
        read_frames_.store(read_frames + frames, std::memory_order_release);
        consumed_.store(position + 1, std::memory_order_release);
        return ReadState::Data;
    }

    std::atomic<uint64_t> accepted{0};
    std::atomic<uint64_t> rejected{0};

private:
    const uint32_t frame_capacity_;
    const uint32_t max_block_frames_;
    const uint32_t channels_;
    std::vector<uint32_t> lengths_;
    std::vector<float> samples_;
    alignas(128) std::atomic<uint64_t> written_{0};
    uint64_t write_offset_ = 0;
    alignas(128) std::atomic<uint64_t> consumed_{0};
    std::atomic<uint64_t> read_frames_{0};
    alignas(128) std::atomic<uint64_t> dropped_{0};
    std::atomic<bool> ended_{false};
};

RawQueueBudget raw_queue_budget(double rate, uint32_t quantum, uint32_t channels) noexcept {
    // Keep callback boundaries for coherent downmix. Reserve lengths for bursts
    // of short callbacks as well as two seconds of nominal device audio.
    const uint32_t blocks = static_cast<uint32_t>(
        std::clamp(8.0 * rate / quantum, 1024.0, 4096.0));
    const uint32_t frame_limit =
        (kRawRingByteBudget - sizeof(RawQueue) - blocks * sizeof(uint32_t)) / (channels * sizeof(float));
    const uint32_t frames = static_cast<uint32_t>(
        std::clamp(2.0 * rate, static_cast<double>(quantum), static_cast<double>(frame_limit)));
    return {frames, blocks, std::min(frames, std::max(4096U, 4 * quantum))};
}

static_assert(std::atomic<uint64_t>::is_always_lock_free);
static_assert(std::atomic<uint32_t>::is_always_lock_free);
static_assert(std::atomic<bool>::is_always_lock_free);

struct RealtimeTapContext {
    RealtimeTapContext(
        RawQueue *requested_queue, uint64_t requested_start_time_ns,
        std::shared_ptr<WakeState> requested_progress = nullptr
    ) : queue(requested_queue), start_time_ns(requested_start_time_ns),
        progress(std::move(requested_progress)) {}

    RawQueue *queue;
    uint64_t start_time_ns;
    const std::shared_ptr<WakeState> progress;
    std::atomic<uint64_t> first_tap_latency_ns{0};
    std::atomic<bool> accepting{false};
    std::atomic<uint32_t> callbacks_in_flight{0};
    std::atomic<bool> tap_in_flight{false};
};

class RealtimeTapCallbackScope final {
public:
    explicit RealtimeTapCallbackScope(RealtimeTapContext *context) noexcept
        : context_(context), producer_(!context->tap_in_flight.exchange(true, std::memory_order_acquire)) {
        // accepting and callbacks_in_flight are one stop handshake. Sequential
        // consistency prevents the store-buffering execution where stop sees
        // zero in-flight callbacks while a late callback sees accepting=true.
        context_->callbacks_in_flight.fetch_add(1, std::memory_order_seq_cst);
    }

    RealtimeTapCallbackScope(const RealtimeTapCallbackScope &) = delete;
    RealtimeTapCallbackScope &operator=(const RealtimeTapCallbackScope &) = delete;

    ~RealtimeTapCallbackScope() {
        if (producer_) context_->tap_in_flight.store(false, std::memory_order_release);
        context_->callbacks_in_flight.fetch_sub(1, std::memory_order_seq_cst);
    }

    bool accepting() const noexcept {
        return context_->accepting.load(std::memory_order_seq_cst);
    }

    bool producer() const noexcept { return producer_; }

private:
    RealtimeTapContext *context_;
    const bool producer_;
};

struct TapInput {
    uint32_t frames;
    AudioStreamBasicDescription format;
    const AudioBufferList *buffers;
};

// Prepare accessors for the two AVFoundation buffer implementations off the tap.
// Unknown exact classes are rejected without dispatch, lazy lookup, or getters.
struct TapBufferAccess {
    struct BufferMethods {
        const Class cls;
        uint32_t (* const length)(id, SEL);
        const void *(* const format)(id, SEL);
        const AudioBufferList *(* const list)(id, SEL);

        explicit BufferMethods(Class type)
            : cls(type),
              length(type == Nil ? nullptr : reinterpret_cast<decltype(length)>(
                  class_getMethodImplementation(type, @selector(frameLength)))),
              format(type == Nil ? nullptr : reinterpret_cast<decltype(format)>(
                  class_getMethodImplementation(type, @selector(format)))),
              list(type == Nil ? nullptr : reinterpret_cast<decltype(list)>(
                  class_getMethodImplementation(type, @selector(audioBufferList)))) {}
    };

    const BufferMethods pcm{[AVAudioPCMBuffer class]};
    const BufferMethods shared{objc_getClass("AVAudioSharedPCMBuffer")};
    const Class format_class = [AVAudioFormat class];
    const AudioStreamBasicDescription *(* const description)(id, SEL) =
        reinterpret_cast<decltype(description)>(
            class_getMethodImplementation(format_class, @selector(streamDescription)));

    TapInput read(AVAudioPCMBuffer *__unsafe_unretained buffer) const noexcept {
        if (buffer == nil) return {};
        const Class cls = object_getClass(buffer);
        const auto *methods = cls == pcm.cls ? &pcm : cls == shared.cls ? &shared : nullptr;
        if (methods == nullptr) return {};
        const auto frames = methods->length(buffer, @selector(frameLength));
        __unsafe_unretained AVAudioFormat *format =
            (__bridge AVAudioFormat *)methods->format(buffer, @selector(format));
        if (object_getClass(format) != format_class) return {frames, {}, nullptr};
        const auto *asbd = description(format, @selector(streamDescription));
        if (asbd == nullptr) return {frames, {}, nullptr};
        return {frames, *asbd, methods->list(buffer, @selector(audioBufferList))};
    }
};

template <typename ReadInput>
bool enqueue_tap_input(
    RealtimeTapContext &tap, ReadInput read, const ConfigurationChange *configuration = nullptr
) noexcept {
    RealtimeTapCallbackScope scope(&tap);
    // A callback arriving after close must never dereference the retired ring.
    if (!scope.accepting() ||
        (configuration != nullptr && configuration->changed.load(std::memory_order_acquire))) {
        return false;
    }
    RawQueue &queue = *tap.queue;
    // A rejected producer cannot query how many frames the callback contains.
    if (!scope.producer()) return queue.reject(0);
    const TapInput input = read();
    const auto &format = input.format;
    const auto *buffers = input.buffers;
    const uint32_t channels = queue.channels();
    bool valid = input.frames > 0 && buffers != nullptr &&
        format.mFormatID == kAudioFormatLinearPCM &&
        (format.mFormatFlags & kAudioFormatFlagIsFloat) != 0 &&
        (format.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0 &&
        (format.mFormatFlags & kAudioFormatFlagIsBigEndian) == kAudioFormatFlagsNativeEndian &&
        format.mBitsPerChannel == 32 && format.mBytesPerFrame == sizeof(float) &&
        format.mChannelsPerFrame >= channels && buffers->mNumberBuffers >= channels;
    const float *planes[kMaximumDownmixChannels];
    for (uint32_t c = 0; valid && c < channels; ++c) {
        const auto &plane = buffers->mBuffers[c];
        valid = plane.mNumberChannels == 1 && plane.mData != nullptr &&
            plane.mDataByteSize / sizeof(float) >= input.frames;
        planes[c] = static_cast<const float *>(plane.mData);
    }
    if (!valid) return queue.reject(input.frames);
    const uint64_t now = monotonic_now_ns();
    if (tap.first_tap_latency_ns.load(std::memory_order_relaxed) == 0) {
        tap.first_tap_latency_ns.store(
            now > tap.start_time_ns ? now - tap.start_time_ns : 1, std::memory_order_release);
    }
    if (!queue.push_channels(planes, input.frames)) return false;
    if (tap.progress != nullptr) tap.progress->last_tap_ns.store(now, std::memory_order_release);
    return true;
}

bool close_raw_if_quiet(RawQueue *raw, const RealtimeTapContext *tap) noexcept {
    if (tap != nullptr && tap->callbacks_in_flight.load(std::memory_order_seq_cst) != 0) {
        return false;
    }
    if (raw != nullptr) raw->end();
    return true;
}

// Single-producer overwriting pre-roll ring for CoreAudio HAL hot standby.
// The producer writes exclusively while in Idle phase, freezes [H, B) at the
// promotion boundary, and never touches the ring again for that session.
// The worker reads the immutable frozen range in chronological order before
// consuming live callbacks from RawQueue starting at frame B.
class StandbyRing final {
public:
    StandbyRing(uint32_t frame_capacity, uint32_t block_capacity, uint32_t channels)
        : frame_capacity_(std::max<uint32_t>(1, frame_capacity)),
          channels_(std::max<uint32_t>(1, channels)),
          lengths_(std::max<uint32_t>(4, block_capacity), 0),
          samples_(static_cast<size_t>(frame_capacity_) * channels_, 0.0F) {}

    uint32_t channels() const noexcept { return channels_; }
    uint32_t frame_capacity() const noexcept { return frame_capacity_; }

    void push_planar(const float *const *source, uint32_t frames) noexcept {
        if (frames == 0) return;
        // Retain the newest suffix when a single callback exceeds the ring
        // budget so promotion never splices stale audio ahead of live audio.
        uint32_t skip = 0;
        if (frames > frame_capacity_) {
            skip = frames - frame_capacity_;
            frames = frame_capacity_;
        }
        advance_head_for(frames);
        const uint32_t offset = write_pos_ % frame_capacity_;
        const uint32_t first = std::min(frames, frame_capacity_ - offset);
        for (uint32_t c = 0; c < channels_; ++c) {
            float *plane = samples_.data() + static_cast<size_t>(c) * frame_capacity_;
            const float *src = source[c] + skip;
            std::memcpy(plane + offset, src, first * sizeof(float));
            if (first < frames) {
                std::memcpy(plane, src + first, (frames - first) * sizeof(float));
            }
        }
        lengths_[write_block_ % lengths_.size()] = frames;
        write_pos_ += frames;
        ++write_block_;
    }

    void push_interleaved(const float *source, uint32_t stride, uint32_t frames) noexcept {
        if (source == nullptr || frames == 0 || stride < channels_) {
            return;
        }
        uint32_t skip = 0;
        if (frames > frame_capacity_) {
            skip = frames - frame_capacity_;
            frames = frame_capacity_;
        }
        const float *src = source + static_cast<size_t>(skip) * stride;
        advance_head_for(frames);
        const uint32_t offset = write_pos_ % frame_capacity_;
        const uint32_t first = std::min(frames, frame_capacity_ - offset);
        for (uint32_t c = 0; c < channels_; ++c) {
            float *plane = samples_.data() + static_cast<size_t>(c) * frame_capacity_;
            for (uint32_t i = 0; i < first; ++i) {
                plane[offset + i] = src[static_cast<size_t>(i) * stride + c];
            }
            for (uint32_t i = first; i < frames; ++i) {
                plane[i - first] = src[static_cast<size_t>(i) * stride + c];
            }
        }
        lengths_[write_block_ % lengths_.size()] = frames;
        write_pos_ += frames;
        ++write_block_;
    }

    // Called exclusively by the producer at the promotion callback boundary.
    uint64_t freeze(bool include_data) noexcept {
        frozen_block_offset_ = 0;
        if (!include_data) {
            frozen_head_block_ = write_block_;
            frozen_tail_block_ = write_block_;
            frozen_read_block_ = write_block_;
            frozen_read_frame_ = write_pos_;
            return 0;
        }
        frozen_head_block_ = head_block_;
        frozen_tail_block_ = write_block_;
        frozen_read_block_ = head_block_;
        frozen_read_frame_ = head_frame_;
        return write_pos_ - head_frame_;
    }

    // Called exclusively by worker_main after observing preroll_ready (acquire).
    // Supports arbitrary destination capacities by chunking large frozen blocks.
    bool pop_frozen(float *const *destination, uint32_t capacity, uint32_t &frames) noexcept {
        if (capacity == 0 || frozen_read_block_ >= frozen_tail_block_) {
            frames = 0;
            return false;
        }
        const uint32_t block_frames = lengths_[frozen_read_block_ % lengths_.size()];
        if (block_frames == 0 || frozen_block_offset_ >= block_frames) {
            frames = 0;
            return false;
        }
        const uint32_t remaining = block_frames - frozen_block_offset_;
        frames = std::min(remaining, capacity);
        const uint32_t offset = frozen_read_frame_ % frame_capacity_;
        const uint32_t first = std::min(frames, frame_capacity_ - offset);
        for (uint32_t c = 0; c < channels_; ++c) {
            const float *plane = samples_.data() + static_cast<size_t>(c) * frame_capacity_;
            std::memcpy(destination[c], plane + offset, first * sizeof(float));
            if (first < frames) {
                std::memcpy(destination[c] + first, plane, (frames - first) * sizeof(float));
            }
        }
        frozen_read_frame_ += frames;
        frozen_block_offset_ += frames;
        if (frozen_block_offset_ >= block_frames) {
            frozen_block_offset_ = 0;
            ++frozen_read_block_;
        }
        return true;
    }

    // Called only after the IOProc is stopped and callbacks are proven silent.
    void wipe() noexcept {
        volatile float *samples = samples_.data();
        for (size_t i = 0; i < samples_.size(); ++i) samples[i] = 0.0F;
        volatile uint32_t *lengths = lengths_.data();
        for (size_t i = 0; i < lengths_.size(); ++i) lengths[i] = 0;
        write_pos_ = 0;
        write_block_ = 0;
        head_block_ = 0;
        head_frame_ = 0;
        frozen_head_block_ = 0;
        frozen_tail_block_ = 0;
        frozen_read_block_ = 0;
        frozen_read_frame_ = 0;
        frozen_block_offset_ = 0;
    }

private:
    void advance_head_for(uint32_t frames) noexcept {
        while (head_block_ < write_block_ &&
               ((write_pos_ + frames) - head_frame_ > frame_capacity_ ||
                (write_block_ - head_block_) >= lengths_.size())) {
            head_frame_ += lengths_[head_block_ % lengths_.size()];
            ++head_block_;
        }
    }

    const uint32_t frame_capacity_;
    const uint32_t channels_;
    std::vector<uint32_t> lengths_;
    std::vector<float> samples_;
    uint64_t write_pos_ = 0;
    uint64_t write_block_ = 0;
    uint64_t head_block_ = 0;
    uint64_t head_frame_ = 0;
    uint64_t frozen_head_block_ = 0;
    uint64_t frozen_tail_block_ = 0;
    uint64_t frozen_read_block_ = 0;
    uint64_t frozen_read_frame_ = 0;
    uint32_t frozen_block_offset_ = 0;
};

enum class HalPhase : uint32_t {
    Idle = 0,
    PromoteRequested = 1,
    Live = 2,
    Closed = 3,
};

struct HalCaptureContext {
    HalCaptureContext(
        RawQueue *requested_raw,
        StandbyRing *requested_standby,
        std::shared_ptr<WakeState> requested_progress,
        std::shared_ptr<ConfigurationChange> requested_configuration,
        uint32_t requested_tap_channels,
        bool requested_interleaved,
        HalPhase initial_phase
    )
        : raw_queue(requested_raw),
          standby_ring(requested_standby),
          progress(std::move(requested_progress)),
          configuration(std::move(requested_configuration)),
          tap_channels(requested_tap_channels),
          interleaved(requested_interleaved),
          phase(static_cast<uint32_t>(initial_phase)),
          preroll_signal(dispatch_semaphore_create(0)) {}

    RawQueue *raw_queue;
    StandbyRing *standby_ring;
    std::shared_ptr<WakeState> progress;
    std::shared_ptr<ConfigurationChange> configuration;
    const uint32_t tap_channels;
    const bool interleaved;

    std::atomic<uint32_t> phase{static_cast<uint32_t>(HalPhase::Closed)};
    std::atomic<bool> include_preroll{false};
    std::atomic<bool> preroll_ready{false};
    dispatch_semaphore_t preroll_signal;
    std::atomic<uint64_t> frozen_preroll_frames{0};
    std::atomic<uint64_t> start_time_ns{0};
    std::atomic<uint64_t> first_tap_latency_ns{0};
    std::atomic<uint64_t> last_callback_ns{0};
    std::atomic<uint32_t> callbacks_in_flight{0};
    std::atomic<bool> tap_in_flight{false};
};

class HalCallbackScope final {
public:
    explicit HalCallbackScope(HalCaptureContext *context) noexcept
        : context_(context),
          producer_(!context->tap_in_flight.exchange(true, std::memory_order_acquire)) {
        context_->callbacks_in_flight.fetch_add(1, std::memory_order_seq_cst);
    }

    HalCallbackScope(const HalCallbackScope &) = delete;
    HalCallbackScope &operator=(const HalCallbackScope &) = delete;

    ~HalCallbackScope() {
        if (producer_) context_->tap_in_flight.store(false, std::memory_order_release);
        context_->callbacks_in_flight.fetch_sub(1, std::memory_order_seq_cst);
    }

    bool producer() const noexcept { return producer_; }

private:
    HalCaptureContext *context_;
    const bool producer_;
};

bool close_hal_raw_if_quiet(RawQueue *raw, const HalCaptureContext *hal) noexcept {
    if (hal != nullptr && hal->callbacks_in_flight.load(std::memory_order_seq_cst) != 0) {
        return false;
    }
    if (raw != nullptr) raw->end();
    return true;
}

bool stop_accepting_hal_callbacks(
    const std::shared_ptr<HalCaptureContext> &hal,
    std::chrono::steady_clock::time_point deadline = std::chrono::steady_clock::time_point::max()
) noexcept {
    if (hal == nullptr) return true;
    hal->phase.store(static_cast<uint32_t>(HalPhase::Closed), std::memory_order_seq_cst);
    unsigned yields = 0;
    while (hal->callbacks_in_flight.load(std::memory_order_seq_cst) != 0) {
        if (deadline != std::chrono::steady_clock::time_point::max() &&
            std::chrono::steady_clock::now() >= deadline) {
            return false;
        }
        if (yields < 64) {
            ++yields;
            std::this_thread::yield();
        } else {
            std::this_thread::sleep_for(std::chrono::microseconds(50));
        }
    }
    return true;
}

OSStatus hal_ioproc_callback(
    AudioObjectID,
    const AudioTimeStamp *,
    const AudioBufferList *inInputData,
    const AudioTimeStamp *,
    AudioBufferList *,
    const AudioTimeStamp *,
    void *inClientData
) noexcept {
    auto *ctx = static_cast<HalCaptureContext *>(inClientData);
    if (ctx == nullptr) return noErr;
    HalCallbackScope scope(ctx);

    const uint32_t raw_phase = ctx->phase.load(std::memory_order_seq_cst);
    if (raw_phase == static_cast<uint32_t>(HalPhase::Closed)) {
        return noErr;
    }
    if (ctx->configuration != nullptr &&
        ctx->configuration->changed.load(std::memory_order_acquire)) {
        return noErr;
    }
    if (!scope.producer()) {
        if (raw_phase == static_cast<uint32_t>(HalPhase::Live) && ctx->raw_queue != nullptr) {
            ctx->raw_queue->reject(0);
        }
        return noErr;
    }

    const uint64_t now = monotonic_now_ns();
    ctx->last_callback_ns.store(now, std::memory_order_release);

    if (inInputData == nullptr || inInputData->mNumberBuffers == 0) {
        if (raw_phase == static_cast<uint32_t>(HalPhase::Live) && ctx->raw_queue != nullptr) {
            ctx->raw_queue->reject(0);
        }
        return noErr;
    }

    const uint32_t channels = ctx->tap_channels;
    uint32_t frames = 0;
    bool use_interleaved = false;
    uint32_t interleaved_stride = 0;
    const float *interleaved_src = nullptr;
    const float *planes[kMaximumDownmixChannels] = {};

    if (!ctx->interleaved && inInputData->mNumberBuffers >= channels &&
        inInputData->mBuffers[0].mNumberChannels == 1) {
        const auto &b0 = inInputData->mBuffers[0];
        if (b0.mData == nullptr || b0.mDataByteSize < sizeof(float)) {
            if (raw_phase == static_cast<uint32_t>(HalPhase::Live) && ctx->raw_queue != nullptr) {
                ctx->raw_queue->reject(0);
            }
            return noErr;
        }
        frames = b0.mDataByteSize / sizeof(float);
        bool valid = frames > 0;
        for (uint32_t c = 0; valid && c < channels; ++c) {
            const auto &buf = inInputData->mBuffers[c];
            valid = buf.mNumberChannels == 1 && buf.mData != nullptr &&
                buf.mDataByteSize / sizeof(float) >= frames;
            planes[c] = static_cast<const float *>(buf.mData);
        }
        if (!valid) {
            if (raw_phase == static_cast<uint32_t>(HalPhase::Live) && ctx->raw_queue != nullptr) {
                ctx->raw_queue->reject(frames);
            }
            return noErr;
        }
    } else {
        const auto &b0 = inInputData->mBuffers[0];
        if (b0.mData == nullptr || b0.mNumberChannels < channels ||
            b0.mDataByteSize < sizeof(float) * b0.mNumberChannels) {
            if (raw_phase == static_cast<uint32_t>(HalPhase::Live) && ctx->raw_queue != nullptr) {
                ctx->raw_queue->reject(0);
            }
            return noErr;
        }
        interleaved_stride = b0.mNumberChannels;
        frames = b0.mDataByteSize / (sizeof(float) * interleaved_stride);
        if (frames == 0) return noErr;
        if (interleaved_stride == 1 && channels == 1) {
            planes[0] = static_cast<const float *>(b0.mData);
        } else {
            use_interleaved = true;
            interleaved_src = static_cast<const float *>(b0.mData);
        }
    }

    if (raw_phase == static_cast<uint32_t>(HalPhase::Idle)) {
        if (ctx->standby_ring != nullptr) {
            if (use_interleaved) {
                ctx->standby_ring->push_interleaved(interleaved_src, interleaved_stride, frames);
            } else {
                ctx->standby_ring->push_planar(planes, frames);
            }
        }
        return noErr;
    }

    uint32_t effective_phase = raw_phase;
    if (effective_phase == static_cast<uint32_t>(HalPhase::PromoteRequested)) {
        // Linearize promotion against a concurrent close_input(abort/drain).
        uint32_t expected = static_cast<uint32_t>(HalPhase::PromoteRequested);
        if (!ctx->phase.compare_exchange_strong(
                expected,
                static_cast<uint32_t>(HalPhase::Live),
                std::memory_order_seq_cst)) {
            return noErr;
        }
        const bool want_preroll = ctx->include_preroll.load(std::memory_order_acquire);
        const uint64_t frozen = ctx->standby_ring != nullptr
            ? ctx->standby_ring->freeze(want_preroll) : 0;
        ctx->frozen_preroll_frames.store(frozen, std::memory_order_release);
        ctx->preroll_ready.store(true, std::memory_order_release);
        if (ctx->preroll_signal != nullptr) {
            dispatch_semaphore_signal(ctx->preroll_signal);
        }
        effective_phase = static_cast<uint32_t>(HalPhase::Live);
    }

    if (effective_phase == static_cast<uint32_t>(HalPhase::Live) && ctx->raw_queue != nullptr) {
        if (ctx->first_tap_latency_ns.load(std::memory_order_relaxed) == 0) {
            const uint64_t start = ctx->start_time_ns.load(std::memory_order_acquire);
            ctx->first_tap_latency_ns.store(
                now > start ? now - start : 1, std::memory_order_release);
        }
        const bool pushed = use_interleaved
            ? ctx->raw_queue->push_interleaved(interleaved_src, interleaved_stride, frames)
            : ctx->raw_queue->push_channels(planes, frames);
        if (pushed && ctx->progress != nullptr) {
            ctx->progress->last_tap_ns.store(now, std::memory_order_release);
        }
    }
    return noErr;
}

class HalRouteObserver final {
public:
    HalRouteObserver(
        AudioDeviceID device,
        bool follow_default,
        std::shared_ptr<ConfigurationChange> configuration,
        std::shared_ptr<WakeState> wake
    ) : device_(device), follow_default_(follow_default),
        configuration_(std::move(configuration)), wake_(std::move(wake)) {
        const auto cfg = configuration_;
        const auto wk = wake_;
        device_block_ = ^(UInt32, const AudioObjectPropertyAddress *) {
            cfg->discontinuities.fetch_or(
                VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE, std::memory_order_release);
            cfg->changed.store(true, std::memory_order_release);
            if (wk != nullptr) wk->signal();
        };
        static constexpr AudioObjectPropertyAddress kDeviceProps[] = {
            {kAudioDevicePropertyDeviceIsAlive, kAudioObjectPropertyScopeGlobal,
             kAudioObjectPropertyElementMain},
            {kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal,
             kAudioObjectPropertyElementMain},
            {kAudioDevicePropertyStreamConfiguration, kAudioObjectPropertyScopeInput,
             kAudioObjectPropertyElementMain},
            {kAudioDevicePropertyStreamFormat, kAudioObjectPropertyScopeInput,
             kAudioObjectPropertyElementMain},
        };
        for (const auto &prop : kDeviceProps) {
            if (AudioObjectAddPropertyListenerBlock(device_, &prop, queue_, device_block_) == noErr) {
                device_props_.push_back(prop);
            }
        }
        if (follow_default_) {
            const AudioDeviceID watched = device_;
            default_block_ = ^(UInt32, const AudioObjectPropertyAddress *) {
                if (default_input_device() != watched) {
                    cfg->discontinuities.fetch_or(
                        VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE, std::memory_order_release);
                    cfg->changed.store(true, std::memory_order_release);
                    if (wk != nullptr) wk->signal();
                }
            };
            const AudioObjectPropertyAddress def_prop = {
                kAudioHardwarePropertyDefaultInputDevice,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            if (AudioObjectAddPropertyListenerBlock(
                    kAudioObjectSystemObject, &def_prop, queue_, default_block_) == noErr) {
                default_registered_ = true;
            }
        }
    }

    ~HalRouteObserver() { unregister(); }

    void unregister() noexcept {
        if (unregistered_) return;
        unregistered_ = true;
        for (const auto &prop : device_props_) {
            AudioObjectRemovePropertyListenerBlock(device_, &prop, queue_, device_block_);
        }
        device_props_.clear();
        if (default_registered_) {
            const AudioObjectPropertyAddress def_prop = {
                kAudioHardwarePropertyDefaultInputDevice,
                kAudioObjectPropertyScopeGlobal,
                kAudioObjectPropertyElementMain
            };
            AudioObjectRemovePropertyListenerBlock(
                kAudioObjectSystemObject, &def_prop, queue_, default_block_);
            default_registered_ = false;
        }
        dispatch_sync(queue_, ^{});
    }

private:
    AudioDeviceID device_;
    bool follow_default_;
    std::shared_ptr<ConfigurationChange> configuration_;
    std::shared_ptr<WakeState> wake_;
    dispatch_queue_t queue_ =
        dispatch_queue_create("com.vocal-more.audio.hal-route", DISPATCH_QUEUE_SERIAL);
    AudioObjectPropertyListenerBlock device_block_ = nil;
    AudioObjectPropertyListenerBlock default_block_ = nil;
    std::vector<AudioObjectPropertyAddress> device_props_;
    bool default_registered_ = false;
    bool unregistered_ = false;
};

class PCMQueue final : public SPSCQueueBase<PCMSlot, int16_t> {
public:
    PCMQueue(uint32_t blocks, uint32_t frames_per_slot)
        : SPSCQueueBase(blocks, frames_per_slot), wake(std::make_shared<WakeState>()) {}

    void reset(bool two_phase = false) {
        // Existing tokens continue to own the previous session's wake and tap clock.
        wake = std::make_shared<WakeState>();
        SPSCQueueBase::reset();
        drained.store(0, std::memory_order_relaxed);
        discarded.store(0, std::memory_order_relaxed);
        mode_.store(two_phase ? Mode::TwoPhase : Mode::Legacy, std::memory_order_relaxed);
    }

    // Used when promoting a running HAL standby stream where the IOProc and
    // route observer already hold shared_ptr copies of `wake` and no PCM or
    // wake tokens have been issued for this stream yet.
    void reset_keep_wake(bool two_phase = false) noexcept {
        wake->pending.store(false, std::memory_order_release);
        wake->last_tap_ns.store(0, std::memory_order_release);
        SPSCQueueBase::reset();
        drained.store(0, std::memory_order_relaxed);
        discarded.store(0, std::memory_order_relaxed);
        mode_.store(two_phase ? Mode::TwoPhase : Mode::Legacy, std::memory_order_relaxed);
    }

    void end() noexcept {
        SPSCQueueBase::end();
        dispatch_semaphore_signal(wake->semaphore);
    }

    std::shared_ptr<WakeState> wake;
    std::atomic<uint64_t> drained{0};
    std::atomic<uint64_t> discarded{0};

#ifdef VM_AUDIO_PIPELINE_PROBE
    std::function<void()> before_full_wait_for_test;
    std::function<void()> before_tap_close_for_test;

    bool full_for_test() noexcept {
        uint64_t position = 0;
        PCMSlot *slot = nullptr;
        return !reserve_write(position, slot);
    }
#endif

    void close_input(
        RealtimeTapContext *tap,
        RawQueue *raw,
        bool abort,
        HalCaptureContext *hal = nullptr
    ) {
        {
            std::lock_guard lock(space_mutex_);
#ifdef VM_AUDIO_PIPELINE_PROBE
            if (before_tap_close_for_test) before_tap_close_for_test();
#endif
            // The full-ring producer decides whether to drop under this same
            // mutex. Once admission closes, its next decision sees the new mode.
            if (tap != nullptr) tap->accepting.store(false, std::memory_order_seq_cst);
            if (hal != nullptr) {
                hal->phase.store(static_cast<uint32_t>(HalPhase::Closed), std::memory_order_seq_cst);
            }
            // An admitted callback may still publish. The drain worker closes
            // raw input once that callback leaves without delaying begin.
            if (hal != nullptr) {
                close_hal_raw_if_quiet(raw, hal);
            } else {
                close_raw_if_quiet(raw, tap);
            }
            mode_.store(abort ? Mode::Aborted : Mode::Draining, std::memory_order_release);
        }
        if (abort) space_available_.notify_one();
        else wake->signal();
    }

    bool draining() const noexcept {
        return mode_.load(std::memory_order_acquire) == Mode::Draining;
    }

    bool aborted() const noexcept {
        return mode_.load(std::memory_order_acquire) == Mode::Aborted;
    }

    void begin_legacy_shutdown() {
        // Legacy callers can stop reading before joining the converter.
        {
            std::lock_guard lock(space_mutex_);
            mode_.store(Mode::LegacyStopping, std::memory_order_release);
        }
        space_available_.notify_one();
    }

    // Only the owner can abandon unread PCM, after the producer has joined.
    void discard_unread() noexcept {
        uint64_t position = 0;
        PCMSlot *slot = nullptr;
        while (try_read(position, slot) == ReadState::Data) {
            discarded.fetch_add(slot->frames, std::memory_order_relaxed);
            publish_read(position);
        }
    }

    bool push(
        const int16_t *source,
        uint32_t frames,
        float rms,
        const std::atomic<bool> *config_changed = nullptr
    ) noexcept {
        if (source == nullptr || frames == 0 || frames > frames_per_slot_) {
            return false;
        }
        uint64_t position = 0;
        PCMSlot *slot = nullptr;
        if (aborted() || !reserve_write(position, slot)) {
#ifdef VM_AUDIO_PIPELINE_PROBE
            if (before_full_wait_for_test) before_full_wait_for_test();
#endif
            std::unique_lock lock(space_mutex_);
            const auto preserve = [&] {
                const auto mode = mode_.load(std::memory_order_relaxed);
                return mode == Mode::Draining || mode == Mode::TwoPhase ||
                    (mode == Mode::Legacy && config_changed != nullptr &&
                     config_changed->load(std::memory_order_acquire));
            };
            if (preserve()) {
                space_available_.wait(lock, [&] {
                    return !preserve() || reserve_write(position, slot);
                });
            }
            if (!aborted() && slot == nullptr) {
                record_drop();
            }
            if (aborted() || slot == nullptr) {
                discarded.fetch_add(frames, std::memory_order_relaxed);
                return false;
            }
        }
        std::memcpy(samples(position), source, frames * sizeof(int16_t));
        slot->frames = frames;
        slot->rms = rms;
        publish_write(position);
        dispatch_semaphore_signal(wake->semaphore);
        return true;
    }

    ReadState pop(
        int16_t *destination,
        uint32_t capacity,
        uint32_t &frames,
        float &rms,
        uint32_t timeout_ms
    ) noexcept {
        uint64_t position = 0;
        PCMSlot *slot = nullptr;
        const auto deadline = dispatch_time(
            DISPATCH_TIME_NOW, static_cast<int64_t>(timeout_ms) * NSEC_PER_MSEC);
        if (dispatch_semaphore_wait(wake->semaphore, deadline) != 0) {
            return ReadState::Timeout;
        }
        // There is one semaphore credit per PCM block, END, and coalesced
        // control wake. A control wake leaves queued audio for the next read.
        if (wake->pending.exchange(false, std::memory_order_acq_rel)) {
            return ReadState::Timeout;
        }
        const ReadState state = try_read(position, slot);
        if (state != ReadState::Data) {
            return state;
        }
        if (slot->frames > capacity) {
            // wait_for_read() already consumed this block's semaphore token.
            // Restore the token so the caller can retry the same head with a
            // large enough destination. Returning Timeout without restoring
            // the token would wedge this published block forever.
            frames = slot->frames;
            dispatch_semaphore_signal(wake->semaphore);
            return ReadState::DestinationTooSmall;
        }
        frames = slot->frames;
        rms = slot->rms;
        std::memcpy(destination, samples(position), frames * sizeof(int16_t));
        {
            // Pair publication with the converter's wait predicate so a pop
            // between the full check and sleep cannot lose its space wake.
            std::lock_guard lock(space_mutex_);
            publish_read(position);
        }
        space_available_.notify_one();
        drained.fetch_add(frames, std::memory_order_relaxed);
        return ReadState::Data;
    }

    bool has_stale_wakeup_for_test() noexcept {
        return dispatch_semaphore_wait(wake->semaphore, DISPATCH_TIME_NOW) == 0;
    }

private:
    enum class Mode { Legacy, TwoPhase, LegacyStopping, Draining, Aborted };
    std::atomic<Mode> mode_{Mode::Legacy};
    std::mutex space_mutex_;
    std::condition_variable space_available_;
};

struct BiquadSection {
    double b0 = 1.0;
    double b1 = 0.0;
    double b2 = 0.0;
    double a1 = 0.0;
    double a2 = 0.0;
    double z1 = 0.0;
    double z2 = 0.0;

    void configure_highpass(double sample_rate, double cutoff_hz, double q) noexcept {
        const double clamped_hz = std::clamp(cutoff_hz, 20.0, sample_rate * 0.45);
        const double w0 = 2.0 * M_PI * clamped_hz / sample_rate;
        const double cos_w0 = std::cos(w0);
        const double sin_w0 = std::sin(w0);
        const double alpha = sin_w0 / (2.0 * q);
        const double a0 = 1.0 + alpha;
        b0 = ((1.0 + cos_w0) * 0.5) / a0;
        b1 = -(1.0 + cos_w0) / a0;
        b2 = ((1.0 + cos_w0) * 0.5) / a0;
        a1 = (-2.0 * cos_w0) / a0;
        a2 = (1.0 - alpha) / a0;
    }

    void reset() noexcept {
        z1 = 0.0;
        z2 = 0.0;
    }

    inline double process(double x) noexcept {
        const double y = b0 * x + z1;
        z1 = b1 * x - a1 * y + z2;
        z2 = b2 * x - a2 * y;
        return y;
    }
};

// 4th-order Butterworth high-pass (-24 dB/oct) composed of two cascaded biquads.
struct ButterworthHighpass4 {
    static constexpr double kQ1 = 0.541196100146197;
    static constexpr double kQ2 = 1.3065629648763766;

    explicit ButterworthHighpass4(uint32_t capacity) : work(capacity) {}

    BiquadSection stage1;
    BiquadSection stage2;
    double configured_rate = 0.0;
    double configured_cutoff = 0.0;
    std::unique_ptr<vDSP_biquad_SetupStructD, decltype(&vDSP_biquad_DestroySetupD)>
        setup{nullptr, vDSP_biquad_DestroySetupD};
    std::vector<double> work;
    double delay[6] = {};
    uint32_t transition_samples = 0;

    void ensure_configured(double sample_rate, double cutoff_hz) noexcept {
        if (std::abs(sample_rate - configured_rate) <= 1.0e-6 &&
            std::abs(cutoff_hz - configured_cutoff) <= 1.0e-6) {
            return;
        }
        if (setup && transition_samples == 0) {
            // Recover the old transposed filter state before changing its
            // coefficients. Applying new coefficients to old vDSP history
            // directly would change the transient at every cutoff adjustment.
            restore_state(stage1, delay);
            restore_state(stage2, delay + 2);
        }
        if (configured_rate != 0.0) transition_samples = 2;
        stage1.configure_highpass(sample_rate, cutoff_hz, kQ1);
        stage2.configure_highpass(sample_rate, cutoff_hz, kQ2);
        const double coefficients[] = {
            stage1.b0, stage1.b1, stage1.b2, stage1.a1, stage1.a2,
            stage2.b0, stage2.b1, stage2.b2, stage2.a1, stage2.a2,
        };
        setup.reset(vDSP_biquad_CreateSetupD(coefficients, 2));
        configured_rate = sample_rate;
        configured_cutoff = cutoff_hz;
    }

    void reset() noexcept {
        stage1.reset();
        stage2.reset();
        std::fill_n(delay, 6, 0.0);
        transition_samples = 0;
    }

    void process_in_place(float *samples, uint32_t frames) noexcept {
        // Two scalar samples establish history under the new coefficients.
        while (frames > 0 && (!setup || transition_samples > 0)) {
            const double x = *samples;
            const double y1 = stage1.process(x);
            const double y2 = stage2.process(y1);
            delay[0] = delay[1]; delay[1] = x;
            delay[2] = delay[3]; delay[3] = y1;
            delay[4] = delay[5]; delay[5] = y2;
            *samples++ = static_cast<float>(y2);
            --frames;
            if (transition_samples > 0) --transition_samples;
        }
        if (frames == 0) return;
        vDSP_vspdp(samples, 1, work.data(), 1, frames);
        vDSP_biquadD(setup.get(), delay, work.data(), 1, work.data(), 1, frames);
        vDSP_vdpsp(work.data(), 1, samples, 1, frames);
    }

private:
    static void restore_state(BiquadSection &stage, const double *history) noexcept {
        stage.z2 = stage.b2 * history[1] - stage.a2 * history[3];
        stage.z1 = stage.b1 * history[1] - stage.a1 * history[3] +
                   (stage.b2 * history[0] - stage.a2 * history[2]);
    }
};

// Two-band soft-knee DRC + thresholded ceiling limiter for low-voice/unvoiced
// whisper speech: splits sub-380 Hz breath/plosive energy from the 380 Hz+
// vowel/formant band with zero algorithmic latency so low-frequency pops never
// duck whispered vowels, while fast high-band release (~22 ms) prevents brief
// sibilant/aspirated bursts from ducking immediately following vowels.
// Preserves normal voiced speech linearly below -16 dBFS and enforces a strict
// -0.5 dBFS asymptotic ceiling.
struct LowVoiceDynamics {
    float envelope = 0.0F;      // High-band (>380 Hz) vowel/formant envelope
    float low_envelope = 0.0F;  // Low-band (<380 Hz) breath/plosive envelope
    float lp_state = 0.0F;      // 1st-order complementary crossover state (~380 Hz)
    float configured_rate = 0.0F;
    float lp_alpha = 0.0F;
    float attack = 0.0F;
    float release = 0.0F;
    float low_release = 0.0F;

    void reset() noexcept {
        envelope = 0.0F;
        low_envelope = 0.0F;
        lp_state = 0.0F;
    }

    static float compute_band_gain(float env) noexcept {
        constexpr float kKneeStartLinear = 0.15848932F;  // -16.0 dBFS (linear below this)
        constexpr float kThresholdDb = -14.0F;
        constexpr float kKneeWidthDb = 4.0F;
        constexpr float kHalfKneeDb = kKneeWidthDb * 0.5F;
        constexpr float kRatio = 2.5F;
        constexpr float kInvSlope = (1.0F / kRatio) - 1.0F;

        if (env <= kKneeStartLinear) {
            return 1.0F;
        }
        const float env_db = 20.0F * std::log10(env);
        const float over_db = env_db - kThresholdDb;
        float gain_db = 0.0F;
        if (over_db >= kHalfKneeDb) {
            gain_db = kInvSlope * over_db;
        } else if (over_db > -kHalfKneeDb) {
            const float delta = over_db + kHalfKneeDb;
            gain_db = kInvSlope * (delta * delta) / (2.0F * kKneeWidthDb);
        }
        return gain_db < 0.0F ? std::exp(gain_db * 0.1151292546F) : 1.0F;
    }

    void process_in_place(float *samples, uint32_t frames, float sample_rate) noexcept {
        constexpr float kCrossoverHz = 380.0F;
        constexpr float kTwoPi = 6.283185307179586F;
        constexpr float kLimiterKnee = 0.708F;     // -3.0 dBFS: linear below this
        constexpr float kLimiterCeiling = 0.944F;  // -0.5 dBFS: smooth asymptotic ceiling
        constexpr float kLimiterHeadroom = kLimiterCeiling - kLimiterKnee;

        const float rate = std::max(8000.0F, sample_rate);
        if (rate != configured_rate) {
            lp_alpha = std::exp(-kTwoPi * kCrossoverHz / rate);
            attack = std::exp(-1.0F / (0.005F * rate));
            release = std::exp(-1.0F / (0.022F * rate));
            low_release = std::exp(-1.0F / (0.040F * rate));
            configured_rate = rate;
        }

        float high_env = envelope;
        float low_env = low_envelope;
        float lp = lp_state;
        const float one_minus_lp = 1.0F - lp_alpha;

        for (uint32_t index = 0; index < frames; ++index) {
            float sample = samples[index];
            if (!std::isfinite(sample)) sample = 0.0F;

            // Complementary 1st-order split: low + high == sample (bit-exact unity pass-through
            // whenever both band gains equal 1.0, with zero added latency).
            lp = lp_alpha * lp + one_minus_lp * sample;
            const float low = lp;
            const float high = sample - low;

            const float low_level = std::abs(low);
            const float low_coeff = low_level > low_env ? attack : low_release;
            low_env = low_coeff * low_env + (1.0F - low_coeff) * low_level;

            const float high_level = std::abs(high);
            const float high_coeff = high_level > high_env ? attack : release;
            high_env = high_coeff * high_env + (1.0F - high_coeff) * high_level;

            const float low_gain = compute_band_gain(low_env);
            const float high_gain = compute_band_gain(high_env);
            if (low_gain < 1.0F || high_gain < 1.0F) {
                sample = low * low_gain + high * high_gain;
            }

            const float abs_sample = std::abs(sample);
            if (abs_sample > kLimiterKnee) {
                const float excess = (abs_sample - kLimiterKnee) / kLimiterHeadroom;
                const float limited = kLimiterKnee + kLimiterHeadroom * std::tanh(excess);
                sample = sample >= 0.0F ? limited : -limited;
            }
            samples[index] = sample;
        }
        envelope = high_env;
        low_envelope = low_env;
        lp_state = lp;
    }
};

struct DspSnapshot {
    float gain;
    bool highpass_enabled;
    float highpass_frequency;
    bool soft_limiter;

    uint64_t pack() const noexcept {
        // Float32 bit patterns in this range fit in 30 bits after subtracting
        // the base. The range includes every effective cutoff of the filter,
        // and zero is reserved for an inactive cutoff.
        uint32_t cutoff = 0;
        if (highpass_frequency > 0.0F) {
            cutoff = std::bit_cast<uint32_t>(std::clamp(highpass_frequency, kMinCutoff, kMaxCutoff))
                - kCutoffBase;
        }
        return std::bit_cast<uint32_t>(gain) | (static_cast<uint64_t>(cutoff) << 32)
            | (highpass_enabled ? kHighpassFlag : 0) | (soft_limiter ? kLimiterFlag : 0);
    }

    static DspSnapshot unpack(uint64_t packed) noexcept {
        const auto cutoff = static_cast<uint32_t>((packed >> 32) & kCutoffMask);
        return {
            std::bit_cast<float>(static_cast<uint32_t>(packed)),
            (packed & kHighpassFlag) != 0,
            cutoff == 0 ? 0.0F : std::bit_cast<float>(cutoff + kCutoffBase),
            (packed & kLimiterFlag) != 0,
        };
    }

private:
    static constexpr float kMinCutoff = 0x1p-32F;
    static constexpr float kMaxCutoff = 0x1p32F;
    static constexpr uint32_t kCutoffBase = std::bit_cast<uint32_t>(kMinCutoff) - 1;
    static constexpr uint64_t kCutoffMask = (uint64_t{1} << 30) - 1;
    static constexpr uint64_t kHighpassFlag = uint64_t{1} << 62;
    static constexpr uint64_t kLimiterFlag = uint64_t{1} << 63;
    static_assert(std::bit_cast<uint32_t>(kMaxCutoff) - kCutoffBase <= kCutoffMask);
};

struct NoiseGateSnapshot {
    static constexpr float kDefaultThresholdDb = -38.0F;
    static constexpr float kMinThresholdDb = -65.0F;
    static constexpr float kMaxThresholdDb = -15.0F;

    bool enabled = false;
    float threshold_db = kDefaultThresholdDb;

    static float sanitize_threshold_db(float value) noexcept {
        if (!std::isfinite(value)) return kDefaultThresholdDb;
        return std::clamp(value, kMinThresholdDb, kMaxThresholdDb);
    }

    uint64_t pack() const noexcept {
        const float clamped = sanitize_threshold_db(threshold_db);
        return static_cast<uint64_t>(std::bit_cast<uint32_t>(clamped))
            | (enabled ? kEnabledFlag : 0);
    }

    static NoiseGateSnapshot unpack(uint64_t packed) noexcept {
        return {
            (packed & kEnabledFlag) != 0,
            sanitize_threshold_db(std::bit_cast<float>(static_cast<uint32_t>(packed))),
        };
    }

private:
    static constexpr uint64_t kEnabledFlag = uint64_t{1} << 32;
};

struct NoiseGateExpander {
    static constexpr float kRatio = 4.0F;
    static constexpr float kKneeWidthDb = 6.0F;
    static constexpr float kHalfKneeDb = kKneeWidthDb * 0.5F;
    static constexpr float kFloorDb = -24.0F;
    static constexpr float kFloorLinear = 0.063095734F;
    static constexpr float kHysteresisDb = 2.0F;

    float envelope = 0.0F;
    float gain = kFloorLinear;
    uint32_t hold_remaining = 0;
    float configured_rate = 0.0F;
    float env_attack = 0.0F;
    float env_release = 0.0F;
    float gain_attack = 0.0F;
    float gain_release = 0.0F;
    uint32_t hold_samples = 0;

    void reset() noexcept {
        envelope = 0.0F;
        gain = kFloorLinear;
        hold_remaining = 0;
    }

    void process_in_place(
        float *samples,
        uint32_t frames,
        float sample_rate,
        float raw_threshold_db
    ) noexcept {
        constexpr float kExpSlope = kRatio - 1.0F;
        const float threshold_db = NoiseGateSnapshot::sanitize_threshold_db(raw_threshold_db);
        const float rate = std::max(8000.0F, sample_rate);
        if (rate != configured_rate) {
            env_attack = std::exp(-1.0F / (0.003F * rate));
            env_release = std::exp(-1.0F / (0.045F * rate));
            gain_attack = std::exp(-1.0F / (0.003F * rate));
            gain_release = std::exp(-1.0F / (0.140F * rate));
            hold_samples = static_cast<uint32_t>(std::lround(0.160 * static_cast<double>(rate)));
            if (hold_remaining > hold_samples) hold_remaining = hold_samples;
            configured_rate = rate;
        }

        float env = envelope;
        float g = gain;
        uint32_t hold = hold_remaining;
        for (uint32_t index = 0; index < frames; ++index) {
            float sample = samples[index];
            if (!std::isfinite(sample)) sample = 0.0F;
            const float level = std::abs(sample);
            const float env_coeff = level > env ? env_attack : env_release;
            env = env_coeff * env + (1.0F - env_coeff) * level;
            const float env_db = env > 1.0e-7F ? 20.0F * std::log10(env) : -140.0F;

            float target_gain = 1.0F;
            if (env_db >= threshold_db || (hold > 0 && env_db >= threshold_db - kHysteresisDb)) {
                hold = hold_samples;
            } else if (hold > 0) {
                --hold;
            } else {
                const float under_db = threshold_db - env_db;
                if (under_db > -kHalfKneeDb) {
                    float gain_db = 0.0F;
                    if (under_db >= kHalfKneeDb) {
                        gain_db = -kExpSlope * under_db;
                    } else {
                        const float delta = under_db + kHalfKneeDb;
                        gain_db = -kExpSlope * (delta * delta) / (2.0F * kKneeWidthDb);
                    }
                    gain_db = std::max(kFloorDb, gain_db);
                    target_gain = std::max(kFloorLinear, std::exp(gain_db * 0.1151292546F));
                }
            }

            const float gain_coeff = target_gain > g ? gain_attack : gain_release;
            g = gain_coeff * g + (1.0F - gain_coeff) * target_gain;
            samples[index] = sample * g;
        }
        envelope = env;
        gain = g;
        hold_remaining = hold;
    }
};

void convert_float_to_pcm(
    const float *source,
    float *work,
    int16_t *destination,
    uint32_t frames,
    const DspSnapshot &dsp,
    float sample_rate,
    LowVoiceDynamics *dynamics,
    float &rms,
    bool pcm_rms = false,
    const NoiseGateSnapshot *noise_gate = nullptr,
    NoiseGateExpander *gate_expander = nullptr
) noexcept {
    const bool apply_gain = std::abs(dsp.gain - 1.0F) > 1.0e-6F;
    const bool apply_gate = noise_gate != nullptr && noise_gate->enabled;
    if (!pcm_rms) vDSP_rmsqv(source, 1, &rms, frames);
    if (apply_gain) {
        vDSP_vsmul(source, 1, &dsp.gain, work, 1, frames);
    } else if ((apply_gate || dsp.soft_limiter) && source != work) {
        std::memcpy(work, source, frames * sizeof(float));
    }
    if (apply_gate) {
        if (gate_expander != nullptr) {
            gate_expander->process_in_place(work, frames, sample_rate, noise_gate->threshold_db);
        } else {
            NoiseGateExpander local_gate;
            local_gate.process_in_place(work, frames, sample_rate, noise_gate->threshold_db);
        }
    }
    if (dsp.soft_limiter) {
        if (dynamics != nullptr) {
            dynamics->process_in_place(work, frames, sample_rate);
        } else {
            LowVoiceDynamics local_dynamics;
            local_dynamics.process_in_place(work, frames, sample_rate);
        }
    }
    const float lower = -1.0F;
    const float upper = 1.0F;
    vDSP_vclip(apply_gain || apply_gate || dsp.soft_limiter ? work : source, 1, &lower, &upper, work, 1, frames);
    const float scale = 32767.0F;
    vDSP_vsmul(work, 1, &scale, work, 1, frames);
    vDSP_vfix16(work, 1, destination, 1, frames);
    if (pcm_rms) {
        vDSP_vflt16(destination, 1, work, 1, frames);
        vDSP_rmsqv(work, 1, &rms, frames);
        rms *= 1.0F / 32768.0F;
    } else if (apply_gain) {
        rms = std::min(1.0F, rms * dsp.gain);
    }
}

}  // namespace

struct vm_audio_wake {
    std::shared_ptr<WakeState> state;
};

struct vm_audio_stream {
    vm_audio_stream(
        int32_t requested_sample_rate,
        uint32_t requested_block_frames,
        uint32_t requested_queue_blocks,
        bool requested_automatic_gain,
        float requested_gain,
        bool requested_highpass,
        float requested_highpass_frequency,
        bool requested_limiter
    )
        : target_sample_rate(requested_sample_rate),
          block_frames(requested_block_frames),
          automatic_gain(requested_automatic_gain),
          dsp(DspSnapshot{
              requested_gain, requested_highpass, requested_highpass_frequency, requested_limiter
          }.pack()),
          pcm_queue(std::make_unique<PCMQueue>(requested_queue_blocks, requested_block_frames)),
          pending(requested_block_frames, 0.0F),
          pcm_work(requested_block_frames, 0),
          highpass_filter(requested_block_frames) {}

    int32_t target_sample_rate;
    uint32_t block_frames;
    bool automatic_gain;
    bool voice_processing = true;
    NSString *__strong input_device = nil;
    uint32_t capture_channels = 1;
    AudioDeviceID selected_device = kAudioObjectUnknown;
    NSString *__strong route_uid = nil;
    UInt32 route_channels = 0;
    std::atomic<uint64_t> dsp;
    std::atomic<uint64_t> noise_gate_dsp{NoiseGateSnapshot{}.pack()};
#ifdef VM_AUDIO_PIPELINE_PROBE
    std::function<void(const DspSnapshot &)> observe_dsp_for_test;
#endif

    AVAudioEngine *__strong engine = nil;
    AVAudioInputNode *__strong input_node = nil;
    AVAudioFormat *__strong prepared_tap_format = nil;
    std::optional<TapBufferAccess> tap_access;
    id __strong configuration_observer = nil;
    const std::shared_ptr<ConfigurationChange> configuration = std::make_shared<ConfigurationChange>();
    AVAudioConverter *__strong converter = nil;
    AVAudioPCMBuffer *__strong converter_input = nil;
    AVAudioPCMBuffer *__strong converter_output = nil;
    std::unique_ptr<RawQueue> raw_queue;
    std::shared_ptr<RealtimeTapContext> tap_context;
    std::unique_ptr<PCMQueue> pcm_queue;
    std::thread worker;

    std::vector<float> pending;
    uint32_t pending_frames = 0;
    std::vector<int16_t> pcm_work;
    ButterworthHighpass4 highpass_filter;
    NoiseGateExpander noise_gate;
    LowVoiceDynamics dynamics;

    std::atomic<bool> started{false};
    std::atomic<double> source_sample_rate{0.0};
    std::atomic<bool> observed_agc{false};
    std::atomic<uint64_t> runtime_fault_count{0};
    std::atomic<int32_t> runtime_fault_code{VM_AUDIO_RUNTIME_FAULT_NONE};
    std::atomic<uint64_t> start_time_ns{0};
    std::atomic<uint64_t> first_tap_latency_ns{0};
    std::atomic<uint64_t> first_pcm_latency_ns{0};
    std::mutex lifecycle_mutex;
    uint32_t native_buffer_frames = 0;
    uint32_t raw_capacity = 0;
    uint32_t tap_channels = 0;
    bool pcm_rms = false;
    bool paused = false;
    bool stop_completed = false;
    bool terminal_cleanup_ok = false;
    uint32_t terminal_cleanup_flags = 0;
    bool two_phase = false;
    bool drain_started = false;
    bool drain_keep_warm = false;
    bool drain_end_read = false;
    bool tap_needs_removal = false;
    bool engine_prepared = false;

    // CoreAudio HAL low-latency & hot-standby state (used when use_hal == true).
    bool use_hal = false;
    bool hal_standby = false;
    bool hal_interleaved = false;
    bool consume_preroll = false;
    bool fast_first_pcm = false;
    bool first_pcm_published = false;
    AudioDeviceID hal_device = kAudioObjectUnknown;
    AudioDeviceIOProcID hal_proc_id = nullptr;
    double route_sample_rate = 0.0;
    std::unique_ptr<HalRouteObserver> hal_route_observer;
    std::unique_ptr<StandbyRing> standby_ring;
    std::shared_ptr<HalCaptureContext> hal_context;
    std::atomic<uint64_t> preroll_frames{0};
};

namespace {

template <typename SetDevice>
bool select_input_device(
    vm_audio_stream *stream, AudioDeviceID selected, AudioDeviceID &route_device,
    SetDevice set_device
) {
    if (selected == kAudioObjectUnknown) return false;
    // The engine may use an internal aggregate for the system default input.
    // Keep that binding so warm route validation continues to follow the default.
    if (selected == route_device) return true;

    struct SettleState {
        std::mutex mutex;
        std::condition_variable notified;
        bool changed = false;
    };
    const auto settle = std::make_shared<SettleState>();
    NSNotificationCenter *center = [NSNotificationCenter defaultCenter];
    id observer = [center
        addObserverForName:AVAudioEngineConfigurationChangeNotification
        object:stream->engine
        queue:nil
        usingBlock:^(NSNotification *) {
            std::lock_guard lock(settle->mutex);
            settle->changed = true;
            settle->notified.notify_one();
        }];
    @try {
        if (set_device(selected) != noErr) return false;
        // Device binding can trigger an asynchronous engine reconfiguration.
        // Let it settle before observing runtime changes or reading the tap format.
        std::unique_lock lock(settle->mutex);
        settle->notified.wait_for(lock, std::chrono::milliseconds(250), [&] {
            return settle->changed;
        });
    } @finally {
        [center removeObserver:observer];
    }
    stream->selected_device = selected;
    route_device = selected;
    stream->configuration->changed.store(false, std::memory_order_release);
    stream->configuration->discontinuities.store(0, std::memory_order_release);
    return true;
}

void observe_configuration_changes(vm_audio_stream *stream) {
    const auto configuration = stream->configuration;
    const auto wake = stream->pcm_queue->wake;
    NSNotificationCenter *center = [NSNotificationCenter defaultCenter];
    id previous = stream->configuration_observer;
    stream->configuration_observer = [center
        addObserverForName:AVAudioEngineConfigurationChangeNotification
        object:stream->engine
        queue:nil
        usingBlock:^(NSNotification *) {
            configuration->discontinuities.fetch_or(
                VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE, std::memory_order_release);
            configuration->changed.store(true, std::memory_order_release);
            wake->signal();
        }];
    // A resume replaces the read semaphore. Overlap registrations so a
    // concurrent notification still invalidates the graph during the swap.
    if (previous != nil) [center removeObserver:previous];
}

void record_runtime_fault(vm_audio_stream *stream, int32_t code) noexcept {
    stream->runtime_fault_code.store(code, std::memory_order_release);
    stream->runtime_fault_count.fetch_add(1, std::memory_order_relaxed);
}

void sanitize_samples(float *samples, uint32_t frames) noexcept {
    for (uint32_t i = 0; i < frames; ++i) {
        if (!std::isfinite(samples[i])) samples[i] = 0.0F;
    }
}

void highpass_in_place(
    vm_audio_stream *stream, float *samples, uint32_t frames, const DspSnapshot &dsp
) noexcept {
    if (!dsp.highpass_enabled || dsp.highpass_frequency <= 0.0F) {
        return;
    }
    const double rate = static_cast<double>(stream->target_sample_rate);
    stream->highpass_filter.ensure_configured(rate, static_cast<double>(dsp.highpass_frequency));
    stream->highpass_filter.process_in_place(samples, frames);
}

void publish_pending(vm_audio_stream *stream, uint32_t frames) noexcept {
    if (frames == 0) {
        return;
    }
    // Take one snapshot for the whole PCM block, including the final partial block.
    auto dsp = DspSnapshot::unpack(stream->dsp.load(std::memory_order_acquire));
    auto noise_gate = NoiseGateSnapshot::unpack(
        stream->noise_gate_dsp.load(std::memory_order_acquire)
    );
    if (stream->voice_processing && stream->automatic_gain) {
        dsp.gain = 1.0F;
        dsp.soft_limiter = false;
        noise_gate.enabled = false;
    }
#ifdef VM_AUDIO_PIPELINE_PROBE
    if (stream->observe_dsp_for_test) stream->observe_dsp_for_test(dsp);
#endif
    highpass_in_place(stream, stream->pending.data(), frames, dsp);
    float rms = 0.0F;
    convert_float_to_pcm(
        stream->pending.data(),
        stream->pending.data(),
        stream->pcm_work.data(),
        frames,
        dsp,
        static_cast<float>(stream->target_sample_rate),
        &stream->dynamics,
        rms,
        stream->pcm_rms,
        &noise_gate,
        &stream->noise_gate
    );
    if (stream->first_pcm_latency_ns.load(std::memory_order_relaxed) == 0) {
        const uint64_t started = stream->start_time_ns.load(std::memory_order_acquire);
        const uint64_t now = monotonic_now_ns();
        const uint64_t latency = now > started ? now - started : 1;
        stream->first_pcm_latency_ns.store(latency, std::memory_order_release);
    }
    stream->pcm_queue->push(stream->pcm_work.data(), frames, rms, &stream->configuration->changed);
}

void consume_converted(
    vm_audio_stream *stream,
    const float *source,
    uint32_t frames
) noexcept {
    uint32_t offset = 0;
    while (offset < frames) {
        const uint32_t target = (stream->fast_first_pcm && !stream->first_pcm_published)
            ? std::min<uint32_t>(stream->block_frames, 320U)
            : stream->block_frames;
        const uint32_t available = target - stream->pending_frames;
        const uint32_t copied = std::min(available, frames - offset);
        std::memcpy(
            stream->pending.data() + stream->pending_frames,
            source + offset,
            copied * sizeof(float)
        );
        stream->pending_frames += copied;
        offset += copied;
        if (stream->pending_frames == target) {
            publish_pending(stream, target);
            stream->pending_frames = 0;
            stream->first_pcm_published = true;
        }
    }
}

bool run_converter(
    vm_audio_stream *stream,
    AVAudioPCMBuffer *input,
    bool finishing
) {
    __block bool supplied = false;
    AVAudioConverterInputBlock provider = ^AVAudioBuffer *(
        AVAudioPacketCount requested_packets,
        AVAudioConverterInputStatus *status
    ) {
        (void)requested_packets;
        if (finishing) {
            *status = AVAudioConverterInputStatus_EndOfStream;
            return nil;
        }
        if (!supplied) {
            supplied = true;
            *status = AVAudioConverterInputStatus_HaveData;
            return input;
        }
        *status = AVAudioConverterInputStatus_NoDataNow;
        return nil;
    };

    for (int attempt = 0; attempt < 32; ++attempt) {
        stream->converter_output.frameLength = 0;
        NSError *error = nil;
        const AVAudioConverterOutputStatus status = [stream->converter
            convertToBuffer:stream->converter_output
            error:&error
            withInputFromBlock:provider];
        const AVAudioFrameCount frames = stream->converter_output.frameLength;
        if (frames > 0) {
            float *const *channels = stream->converter_output.floatChannelData;
            if (channels == nullptr || channels[0] == nullptr) {
                return false;
            }
            consume_converted(stream, channels[0], frames);
        }
        if (error != nil || status == AVAudioConverterOutputStatus_Error) {
            return false;
        }
        if (status == AVAudioConverterOutputStatus_HaveData) {
            continue;
        }
        if (finishing && status == AVAudioConverterOutputStatus_EndOfStream) {
            return true;
        }
        if (!finishing && status == AVAudioConverterOutputStatus_InputRanDry) {
            return true;
        }
        return false;
    }
    return false;
}

void worker_main(vm_audio_stream *stream, uint32_t raw_capacity) noexcept {
    @autoreleasepool {
        try {
            @try {
                bool conversion_failed = false;
                float *const *input_channels = stream->converter_input.floatChannelData;
                float *input = input_channels == nullptr ? nullptr : input_channels[0];
                const bool converting = stream->converter != nil;
                if (input == nullptr) {
                    record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_CONVERTER_INPUT_UNAVAILABLE);
                    conversion_failed = true;
                }
                const uint32_t channels = stream->raw_queue->channels();
                const size_t plane_samples = channels > 1 ? static_cast<size_t>(channels) * raw_capacity : 0;
                std::vector<float> raw_planes(plane_samples);
                std::vector<double> downmix_scratch(plane_samples);
                float *planes[kMaximumDownmixChannels] = {input};
                if (channels > 1) {
                    for (uint32_t c = 0; c < channels; ++c) {
                        planes[c] = raw_planes.data() + static_cast<size_t>(c) * raw_capacity;
                    }
                }
                constexpr auto fast_poll = std::chrono::microseconds(250);
                constexpr auto idle_poll = std::chrono::microseconds(1000);
                const auto startup_deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(250);
                auto backoff = fast_poll;
                bool configuration_fault_recorded = false;
                const auto process_raw_block = [&](uint32_t frames) {
                    for (uint32_t c = 0; c < channels; ++c) sanitize_samples(planes[c], frames);
                    if (channels > 1) {
                        coherent_downmix(planes, channels, frames, input, downmix_scratch.data());
                    }
                    if (!converting) {
                        consume_converted(stream, input, frames);
                        return;
                    }
                    @autoreleasepool {
                        stream->converter_input.frameLength = frames;
                        if (!run_converter(stream, stream->converter_input, false)) {
                            record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_CONVERTER_FAILED);
                            conversion_failed = true;
                        }
                    }
                };
                if (!conversion_failed && stream->consume_preroll &&
                    stream->hal_context != nullptr && stream->standby_ring != nullptr) {
                    auto *hal = stream->hal_context.get();
                    while (!conversion_failed && !stream->pcm_queue->aborted() &&
                           !hal->preroll_ready.load(std::memory_order_acquire)) {
                        if (stream->configuration->changed.load(std::memory_order_acquire)) {
                            if (!configuration_fault_recorded) {
                                record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE);
                                configuration_fault_recorded = true;
                            }
                            hal->phase.store(static_cast<uint32_t>(HalPhase::Closed), std::memory_order_seq_cst);
                            if (close_hal_raw_if_quiet(stream->raw_queue.get(), hal)) break;
                        }
                        if (stream->pcm_queue->draining() &&
                            close_hal_raw_if_quiet(stream->raw_queue.get(), hal)) {
                            break;
                        }
                        if (hal->preroll_signal != nullptr) {
                            dispatch_semaphore_wait(
                                hal->preroll_signal,
                                dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_MSEC));
                        } else {
                            std::this_thread::sleep_for(fast_poll);
                        }
                    }
                    if (!conversion_failed && !stream->pcm_queue->aborted() &&
                        hal->preroll_ready.load(std::memory_order_acquire)) {
                        uint32_t frames = 0;
                        while (!conversion_failed && !stream->pcm_queue->aborted() &&
                               stream->standby_ring->pop_frozen(planes, raw_capacity, frames)) {
                            stream->raw_queue->accepted.fetch_add(frames, std::memory_order_relaxed);
                            stream->preroll_frames.fetch_add(frames, std::memory_order_relaxed);
                            process_raw_block(frames);
                        }
                    }
                }
                while (!conversion_failed && !stream->pcm_queue->aborted()) {
                    if (stream->configuration->changed.load(std::memory_order_acquire)) {
                        if (!configuration_fault_recorded) {
                            record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE);
                            configuration_fault_recorded = true;
                        }
                        if (auto *hal = stream->hal_context.get()) {
                            hal->phase.store(static_cast<uint32_t>(HalPhase::Closed), std::memory_order_seq_cst);
                            close_hal_raw_if_quiet(stream->raw_queue.get(), hal);
                        } else {
                            auto *tap = stream->tap_context.get();
                            if (tap != nullptr) tap->accepting.store(false, std::memory_order_seq_cst);
                            close_raw_if_quiet(stream->raw_queue.get(), tap);
                        }
                    }
                    uint32_t frames = 0;
                    const auto state = stream->raw_queue->pop_channels(planes, raw_capacity, frames);
                    if (state == RawQueue::ReadState::End) break;
                    if (state == RawQueue::ReadState::Timeout) {
                        if (stream->pcm_queue->draining() &&
                            (stream->hal_context != nullptr
                                ? close_hal_raw_if_quiet(stream->raw_queue.get(), stream->hal_context.get())
                                : close_raw_if_quiet(stream->raw_queue.get(), stream->tap_context.get()))) {
                            continue;
                        }
                        std::this_thread::sleep_for(backoff);
                        if (std::chrono::steady_clock::now() >= startup_deadline ||
                            stream->first_pcm_latency_ns.load(std::memory_order_relaxed) != 0) {
                            backoff = std::min(2 * backoff, idle_poll);
                        }
                        continue;
                    }
                    if (state == RawQueue::ReadState::DestinationTooSmall) {
                        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_CONVERTER_INPUT_UNAVAILABLE);
                        conversion_failed = true;
                        continue;
                    }
                    backoff = fast_poll;
                    process_raw_block(frames);
                }
                if (!conversion_failed && !stream->pcm_queue->aborted() &&
                    converting && !run_converter(stream, nil, true)) {
                    record_runtime_fault(
                        stream,
                        VM_AUDIO_RUNTIME_FAULT_CONVERTER_FAILED
                    );
                    conversion_failed = true;
                }
                if (!conversion_failed && stream->pending_frames > 0) {
                    publish_pending(stream, stream->pending_frames);
                    stream->pending_frames = 0;
                }
            } @catch (NSException *exception) {
                (void)exception;
                record_runtime_fault(
                    stream,
                    VM_AUDIO_RUNTIME_FAULT_CONVERTER_FAILED
                );
            }
        } catch (...) {
            record_runtime_fault(
                stream,
                VM_AUDIO_RUNTIME_FAULT_CONVERTER_FAILED
            );
        }
        stream->pcm_queue->discarded.fetch_add(stream->pending_frames, std::memory_order_relaxed);
        stream->pending_frames = 0;
        // Always release a blocked Python reader, including exception paths.
        stream->pcm_queue->end();
    }
}

bool stop_accepting_tap_callbacks(
    const std::shared_ptr<RealtimeTapContext> &tap_context,
    std::chrono::steady_clock::time_point deadline = std::chrono::steady_clock::time_point::max()
) noexcept {
    if (tap_context == nullptr) {
        return true;
    }
    tap_context->accepting.store(false, std::memory_order_seq_cst);
    unsigned yields = 0;
    while (tap_context->callbacks_in_flight.load(std::memory_order_seq_cst) != 0) {
        if (deadline != std::chrono::steady_clock::time_point::max() &&
            std::chrono::steady_clock::now() >= deadline) {
            return false;
        }
        if (yields < 64) {
            ++yields;
            std::this_thread::yield();
        } else {
            std::this_thread::sleep_for(std::chrono::microseconds(50));
        }
    }
    return true;
}

bool prepare_hal_buffers_locked(
    vm_audio_stream *stream,
    AudioDeviceID device,
    bool explicit_device,
    const HalInputFormat &fmt,
    uint32_t preroll_ms,
    char *error_buffer,
    size_t error_capacity
) {
    const double source_rate = fmt.sample_rate;
    const double estimated_native_frames =
        static_cast<double>(stream->block_frames) *
        source_rate /
        static_cast<double>(stream->target_sample_rate);
    if (!std::isfinite(estimated_native_frames) ||
        estimated_native_frames < 1.0 ||
        estimated_native_frames > static_cast<double>(kMaximumNativeBufferFrames)) {
        write_error(error_buffer, error_capacity, "Native audio buffer size is outside safe bounds");
        return false;
    }
    const uint32_t native_buffer_frames =
        static_cast<uint32_t>(std::llround(estimated_native_frames));
    const uint32_t hal_quantum = std::clamp<uint32_t>(device_buffer_frame_size(device), 0, kMaximumNativeBufferFrames);
    const uint32_t sized_native_frames = std::max(native_buffer_frames, hal_quantum);
    const uint32_t tap_channels = std::min(stream->capture_channels, fmt.total_channels);
    const auto budget = raw_queue_budget(source_rate, sized_native_frames, tap_channels);
    const uint32_t raw_capacity = budget.max_block_frames;

    AVAudioFormat *source_format = [[AVAudioFormat alloc]
        initStandardFormatWithSampleRate:source_rate channels:1];
    const bool same_rate = std::abs(source_rate - stream->target_sample_rate) < 1.0e-3;
    AVAudioConverter *converter = nil;
    AVAudioPCMBuffer *converter_output = nil;
    if (!same_rate) {
        AVAudioFormat *target_format = [[AVAudioFormat alloc]
            initStandardFormatWithSampleRate:stream->target_sample_rate channels:1];
        converter = [[AVAudioConverter alloc]
            initFromFormat:source_format toFormat:target_format];
        converter.sampleRateConverterQuality = AVAudioQualityHigh;
        converter_output = [[AVAudioPCMBuffer alloc]
            initWithPCMFormat:target_format
            frameCapacity:std::max<uint32_t>(stream->block_frames * 4, 4096)];
    }
    AVAudioPCMBuffer *converter_input = [[AVAudioPCMBuffer alloc]
        initWithPCMFormat:source_format frameCapacity:raw_capacity];
    if (converter_input == nil || (!same_rate && (converter == nil || converter_output == nil))) {
        write_error(error_buffer, error_capacity, "Native converter buffers could not be allocated");
        return false;
    }

    stream->use_hal = true;
    stream->hal_device = device;
    stream->selected_device = explicit_device ? device : kAudioObjectUnknown;
    stream->hal_interleaved = fmt.interleaved;
    stream->route_uid = device_string(device, kAudioDevicePropertyDeviceUID);
    stream->route_channels = fmt.total_channels;
    stream->route_sample_rate = source_rate;
    stream->tap_channels = tap_channels;
    stream->native_buffer_frames = native_buffer_frames;
    stream->raw_capacity = raw_capacity;
    stream->raw_queue = std::make_unique<RawQueue>(budget, tap_channels);
    stream->converter = converter;
    stream->converter_input = converter_input;
    stream->converter_output = converter_output;
    stream->source_sample_rate.store(source_rate, std::memory_order_release);
    stream->observed_agc.store(false, std::memory_order_release);
    stream->fast_first_pcm = true;
    stream->configuration->changed.store(false, std::memory_order_release);
    stream->configuration->discontinuities.store(0, std::memory_order_release);
    if (preroll_ms > 0) {
        const uint32_t clamped_ms = std::clamp<uint32_t>(preroll_ms, 50, 500);
        const uint32_t ring_frames = std::max<uint32_t>(
            1024, static_cast<uint32_t>(std::ceil(source_rate * clamped_ms / 1000.0)));
        const uint32_t block_slots = std::clamp<uint32_t>(ring_frames / 64 + 32, 64, 512);
        stream->standby_ring = std::make_unique<StandbyRing>(ring_frames, block_slots, tap_channels);
    } else {
        stream->standby_ring.reset();
    }
    stream->hal_route_observer = std::make_unique<HalRouteObserver>(
        device, !explicit_device, stream->configuration, stream->pcm_queue->wake);
    return true;
}

bool install_hal_session_locked(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
) {
    if (stream->hal_device == kAudioObjectUnknown || stream->converter_input == nil ||
        stream->raw_queue == nullptr || stream->raw_capacity == 0) {
        write_error(error_buffer, error_capacity, "Native HAL audio graph is unavailable");
        return false;
    }
    stream->start_time_ns.store(monotonic_now_ns(), std::memory_order_release);
    stream->first_tap_latency_ns.store(0, std::memory_order_release);
    stream->first_pcm_latency_ns.store(0, std::memory_order_release);
    stream->preroll_frames.store(0, std::memory_order_release);
    stream->pending_frames = 0;
    stream->first_pcm_published = false;
    stream->consume_preroll = false;
    stream->highpass_filter.reset();
    stream->noise_gate.reset();
    stream->dynamics.reset();
    [stream->converter reset];
    stream->pcm_queue->reset(stream->two_phase);
    stream->raw_queue->reset();
    stream->drain_end_read = false;

    const bool follow_default = stream->selected_device == kAudioObjectUnknown;
    stream->hal_route_observer = std::make_unique<HalRouteObserver>(
        stream->hal_device, follow_default, stream->configuration, stream->pcm_queue->wake);
    if (stream->configuration->changed.load(std::memory_order_acquire) ||
        !device_is_alive(stream->hal_device)) {
        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE);
        write_error(error_buffer, error_capacity, "Native audio device configuration changed");
        return false;
    }
    const HalInputFormat live_fmt = read_hal_input_format(stream->hal_device, stream->capture_channels);
    if (!live_fmt.supported ||
        std::abs(live_fmt.sample_rate - stream->route_sample_rate) >= 1.0e-3 ||
        live_fmt.total_channels != stream->route_channels ||
        live_fmt.interleaved != stream->hal_interleaved) {
        stream->configuration->discontinuities.fetch_or(
            VM_AUDIO_DISCONTINUITY_FORMAT_MISMATCH, std::memory_order_release);
        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_FORMAT_MISMATCH);
        write_error(error_buffer, error_capacity, "Native audio tap format changed");
        return false;
    }

    stream->hal_context = std::make_shared<HalCaptureContext>(
        stream->raw_queue.get(),
        nullptr,
        stream->pcm_queue->wake,
        stream->configuration,
        stream->tap_channels,
        stream->hal_interleaved,
        HalPhase::Live
    );
    stream->hal_context->start_time_ns.store(
        stream->start_time_ns.load(std::memory_order_acquire), std::memory_order_release);
    stream->started.store(true, std::memory_order_release);
    stream->worker = std::thread(worker_main, stream, stream->raw_capacity);

    AudioDeviceIOProcID proc_id = nullptr;
    const OSStatus create_status = AudioDeviceCreateIOProcID(
        stream->hal_device, hal_ioproc_callback, stream->hal_context.get(), &proc_id);
    if (create_status != noErr || proc_id == nullptr) {
        write_error(error_buffer, error_capacity, "CoreAudio HAL IOProc creation failed");
        return false;
    }
    stream->hal_proc_id = proc_id;
    stream->tap_needs_removal = true;
    const OSStatus start_status = AudioDeviceStart(stream->hal_device, proc_id);
    if (start_status != noErr) {
        write_error(error_buffer, error_capacity, "CoreAudio HAL device failed to start");
        return false;
    }
    stream->paused = false;
    stream->hal_standby = false;
    return true;
}

bool install_session_locked(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
) {
    if (stream->use_hal) {
        return install_hal_session_locked(stream, error_buffer, error_capacity);
    }
    AVAudioEngine *engine = stream->engine;
    AVAudioInputNode *input_node = stream->input_node;
    if (engine == nil || input_node == nil || stream->converter_input == nil ||
        stream->raw_capacity == 0 || stream->native_buffer_frames == 0) {
        write_error(error_buffer, error_capacity, "Native audio graph is unavailable");
        return false;
    }

    stream->start_time_ns.store(monotonic_now_ns(), std::memory_order_release);
    stream->first_tap_latency_ns.store(0, std::memory_order_release);
    stream->first_pcm_latency_ns.store(0, std::memory_order_release);
    stream->preroll_frames.store(0, std::memory_order_release);
    stream->pending_frames = 0;
    stream->first_pcm_published = false;
    stream->consume_preroll = false;
    stream->highpass_filter.reset();
    stream->noise_gate.reset();
    stream->dynamics.reset();
    [stream->converter reset];
    stream->pcm_queue->reset(stream->two_phase);
    stream->raw_queue->reset();
    stream->drain_end_read = false;
    observe_configuration_changes(stream);
    if (stream->configuration->changed.load(std::memory_order_acquire)) {
        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE);
        write_error(error_buffer, error_capacity, "Native audio engine configuration changed");
        return false;
    }
    AVAudioFormat *tap_format = [input_node outputFormatForBus:0];
    const uint32_t capture_channels = std::min(stream->capture_channels, tap_format.channelCount);
    if (capture_channels != stream->tap_channels || ![tap_format isEqual:stream->prepared_tap_format]) {
        stream->configuration->discontinuities.fetch_or(
            VM_AUDIO_DISCONTINUITY_FORMAT_MISMATCH, std::memory_order_release);
        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_FORMAT_MISMATCH);
        write_error(error_buffer, error_capacity, "Native audio tap format changed");
        return false;
    }
    stream->tap_context = std::make_shared<RealtimeTapContext>(
        stream->raw_queue.get(),
        stream->start_time_ns.load(std::memory_order_acquire),
        stream->pcm_queue->wake
    );
    stream->tap_context->accepting.store(true, std::memory_order_seq_cst);
    const std::shared_ptr<RealtimeTapContext> captured_context =
        stream->tap_context;
    const auto configuration = stream->configuration;
    // Both cleanup paths can now stop a partially installed session.
    stream->started.store(true, std::memory_order_release);
    const TapBufferAccess access = *stream->tap_access;
    stream->worker = std::thread(worker_main, stream, stream->raw_capacity);
    stream->tap_needs_removal = true;
    [input_node installTapOnBus:0
        bufferSize:stream->native_buffer_frames
        format:tap_format
        block:^(AVAudioPCMBuffer *__unsafe_unretained buffer, AVAudioTime *__unsafe_unretained) {
            enqueue_tap_input(*captured_context, [&] { return access.read(buffer); }, configuration.get());
        }];
    if (!stream->engine_prepared) {
        [engine prepare];
        stream->engine_prepared = true;
    }
    NSError *start_error = nil;
    if (![engine startAndReturnError:&start_error]) {
        write_error(
            error_buffer,
            error_capacity,
            start_error.localizedDescription ?: @"AVAudioEngine failed to start"
        );
        return false;
    }
    if (input_node.isVoiceProcessingEnabled != stream->voice_processing ||
        (stream->voice_processing && input_node.isVoiceProcessingAGCEnabled != stream->automatic_gain)) {
        write_error(
            error_buffer,
            error_capacity,
            "Running voice-processing state mismatch"
        );
        return false;
    }
    stream->observed_agc.store(
        stream->voice_processing && input_node.isVoiceProcessingAGCEnabled,
        std::memory_order_release
    );
    stream->started.store(true, std::memory_order_release);
    stream->paused = false;
    return true;
}

bool stop_hal_ioproc_locked(vm_audio_stream *stream, uint32_t &flags) noexcept {
    if (stream->hal_proc_id != nullptr) {
        const OSStatus stop_st = AudioDeviceStop(stream->hal_device, stream->hal_proc_id);
        if (stop_st == noErr || device_confirmed_gone(stream->hal_device)) {
            flags |= VM_AUDIO_CLEANUP_ENGINE_STOPPED;
        } else {
            record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_ENGINE_STOP_FAILED);
        }
    } else {
        flags |= VM_AUDIO_CLEANUP_ENGINE_STOPPED;
    }
    const auto callback_deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(100);
    if (stop_accepting_hal_callbacks(stream->hal_context, callback_deadline)) {
        flags |= VM_AUDIO_CLEANUP_CALLBACKS_SILENT;
        if (stream->raw_queue != nullptr) stream->raw_queue->end();
        if (stream->hal_context != nullptr) {
            stream->first_tap_latency_ns.store(
                stream->hal_context->first_tap_latency_ns.load(std::memory_order_acquire),
                std::memory_order_release);
        }
    }
    if (stream->hal_proc_id != nullptr) {
        if ((flags & VM_AUDIO_CLEANUP_CALLBACKS_SILENT) != 0) {
            const OSStatus destroy_st = AudioDeviceDestroyIOProcID(stream->hal_device, stream->hal_proc_id);
            if (destroy_st == noErr || device_confirmed_gone(stream->hal_device)) {
                stream->hal_proc_id = nullptr;
                stream->tap_needs_removal = false;
            } else {
                record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_REMOVE_TAP_FAILED);
            }
        } else {
            record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_REMOVE_TAP_FAILED);
        }
    } else {
        stream->tap_needs_removal = false;
    }
    if (!stream->tap_needs_removal && stream->hal_proc_id == nullptr) {
        flags |= VM_AUDIO_CLEANUP_TAP_REMOVED;
    }
    return (flags & (VM_AUDIO_CLEANUP_ENGINE_STOPPED |
                     VM_AUDIO_CLEANUP_CALLBACKS_SILENT |
                     VM_AUDIO_CLEANUP_TAP_REMOVED)) ==
        (VM_AUDIO_CLEANUP_ENGINE_STOPPED |
         VM_AUDIO_CLEANUP_CALLBACKS_SILENT |
         VM_AUDIO_CLEANUP_TAP_REMOVED);
}

bool pause_session_locked(vm_audio_stream *stream) noexcept {
    if (!stream->started.load(std::memory_order_acquire)) {
        return stream->paused;
    }
    if (stream->use_hal) {
        if (stream->hal_context != nullptr) {
            stream->hal_context->phase.store(
                static_cast<uint32_t>(HalPhase::Closed), std::memory_order_seq_cst);
        }
        stream->pcm_queue->begin_legacy_shutdown();
        uint32_t flags = 0;
        const bool hal_ok = stop_hal_ioproc_locked(stream, flags);
        if ((flags & VM_AUDIO_CLEANUP_CALLBACKS_SILENT) == 0) {
            // Keep hal_context, raw_queue, and standby_ring alive while an
            // unverified callback may still execute on the HAL thread.
            stream->paused = false;
            return false;
        }
        try {
            if (stream->worker.joinable()) {
                stream->worker.join();
            } else if (stream->pcm_queue != nullptr) {
                stream->pcm_queue->end();
            }
        } catch (...) {
            stream->paused = false;
            return false;
        }
        if (!hal_ok) {
            // IOProc destruction was not confirmed; retain hal_context and
            // standby_ring to prevent any UAF on a still-registered callback.
            stream->paused = false;
            return false;
        }
        if (stream->standby_ring != nullptr) stream->standby_ring->wipe();
        stream->started.store(false, std::memory_order_release);
        stream->hal_context.reset();
        stream->hal_standby = false;
        stream->consume_preroll = false;
        stream->paused = true;
        return true;
    }
    const std::shared_ptr<RealtimeTapContext> tap_context = stream->tap_context;
    if (tap_context != nullptr) {
        tap_context->accepting.store(false, std::memory_order_seq_cst);
    }
    stream->pcm_queue->begin_legacy_shutdown();
    @try {
        [stream->input_node removeTapOnBus:0];
        stream->tap_needs_removal = false;
    } @catch (NSException *exception) {
        (void)exception;
        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_REMOVE_TAP_FAILED);
    }
    @try {
        [stream->engine pause];
    } @catch (NSException *exception) {
        (void)exception;
        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_ENGINE_STOP_FAILED);
    }
    stop_accepting_tap_callbacks(tap_context);
    if (tap_context != nullptr) {
        stream->first_tap_latency_ns.store(
            tap_context->first_tap_latency_ns.load(std::memory_order_acquire),
            std::memory_order_release
        );
    }
    if (stream->raw_queue != nullptr) {
        stream->raw_queue->end();
    }
    try {
        if (stream->worker.joinable()) {
            stream->worker.join();
        } else if (stream->pcm_queue != nullptr) {
            stream->pcm_queue->end();
        }
    } catch (...) {
        return false;
    }
    stream->started.store(false, std::memory_order_release);
    stream->tap_context.reset();
    stream->paused = true;
    return true;
}

bool disable_voice_processing(vm_audio_stream *stream) noexcept {
    if (stream->input_node != nil && stream->voice_processing) {
        @try {
            NSError *disable_error = nil;
            if ([stream->input_node setVoiceProcessingEnabled:NO error:&disable_error]) {
                return true;
            }
        } @catch (NSException *exception) {
            (void)exception;
        }
        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_DISABLE_VOICE_PROCESSING_FAILED);
        return false;
    }
    return true;
}

void release_stopped_graph(vm_audio_stream *stream, uint32_t flags, bool cleanup_ok) noexcept {
    stream->started.store(false, std::memory_order_release);
    stream->tap_context.reset();
    stream->hal_context.reset();
    if (stream->hal_route_observer != nullptr) {
        stream->hal_route_observer->unregister();
        stream->hal_route_observer.reset();
    }
    if (stream->standby_ring != nullptr) {
        stream->standby_ring->wipe();
        stream->standby_ring.reset();
    }
    stream->hal_standby = false;
    stream->consume_preroll = false;
    stream->converter_input = nil;
    stream->converter_output = nil;
    stream->converter = nil;
    stream->input_node = nil;
    stream->prepared_tap_format = nil;
    if (stream->configuration_observer != nil) {
        [[NSNotificationCenter defaultCenter] removeObserver:stream->configuration_observer];
        stream->configuration_observer = nil;
    }
    stream->engine = nil;
    stream->engine_prepared = false;
    stream->paused = false;
    stream->terminal_cleanup_flags = flags;
    stream->terminal_cleanup_ok = cleanup_ok;
    stream->stop_completed = true;
}

void abort_drain_locked(vm_audio_stream *stream) {
    stream->pcm_queue->close_input(
        stream->tap_context.get(), stream->raw_queue.get(), true, stream->hal_context.get());
    stream->drain_started = true;
}

bool finish_drain_locked(vm_audio_stream *stream, bool keep_warm, uint32_t &flags) noexcept {
    if (stream->use_hal) {
        // Stop HAL callbacks first if aborting before worker exit, or join
        // worker first if it already observed END during normal drain.
        if (stream->pcm_queue->aborted()) {
            stop_hal_ioproc_locked(stream, flags);
        }
        try {
            if (stream->worker.joinable()) {
                stream->worker.join();
            } else {
                stream->pcm_queue->end();
            }
            flags |= VM_AUDIO_CLEANUP_WORKER_EXITED;
        } catch (...) {
            // Keep the graph allocated until teardown can prove the worker exited.
        }
        if (!stream->pcm_queue->aborted()) {
            stop_hal_ioproc_locked(stream, flags);
        }
        if (stream->pcm_queue->aborted() && (flags & VM_AUDIO_CLEANUP_WORKER_EXITED) != 0) {
            stream->pcm_queue->discard_unread();
        }
        if (flags != VM_AUDIO_CLEANUP_ALL) {
            return false;
        }
        if (stream->standby_ring != nullptr) stream->standby_ring->wipe();
        stream->drain_started = false;
        stream->hal_standby = false;
        stream->consume_preroll = false;
        if (keep_warm) {
            stream->started.store(false, std::memory_order_release);
            stream->hal_context.reset();
            stream->paused = true;
        } else {
            release_stopped_graph(stream, flags, true);
        }
        return true;
    }
    try {
        if (stream->worker.joinable()) {
            stream->worker.join();
        } else {
            stream->pcm_queue->end();
        }
        flags |= VM_AUDIO_CLEANUP_WORKER_EXITED;
    } catch (...) {
        // Keep the graph allocated until teardown can prove the worker exited.
    }
    if (stream->tap_needs_removal) {
        @try {
            [stream->input_node removeTapOnBus:0];
            stream->tap_needs_removal = false;
        } @catch (NSException *exception) {
            (void)exception;
            record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_REMOVE_TAP_FAILED);
        }
    }
    if (!stream->tap_needs_removal) {
        flags |= VM_AUDIO_CLEANUP_TAP_REMOVED;
    }
    @try {
        if (keep_warm) {
            [stream->engine pause];
        } else {
            [stream->engine stop];
        }
        if (!stream->engine.isRunning) {
            flags |= VM_AUDIO_CLEANUP_ENGINE_STOPPED;
        }
    } @catch (NSException *exception) {
        (void)exception;
    }
    if ((flags & VM_AUDIO_CLEANUP_ENGINE_STOPPED) == 0) {
        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_ENGINE_STOP_FAILED);
    }
    const auto &tap = stream->tap_context;
    const auto callback_deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(100);
    if (stop_accepting_tap_callbacks(tap, callback_deadline)) {
        flags |= VM_AUDIO_CLEANUP_CALLBACKS_SILENT;
        if (stream->raw_queue != nullptr) stream->raw_queue->end();
        if (tap != nullptr) {
            stream->first_tap_latency_ns.store(
                tap->first_tap_latency_ns.load(std::memory_order_acquire), std::memory_order_release);
        }
    }
    if (stream->pcm_queue->aborted() && (flags & VM_AUDIO_CLEANUP_WORKER_EXITED) != 0) {
        stream->pcm_queue->discard_unread();
    }
    if (flags != VM_AUDIO_CLEANUP_ALL) {
        return false;
    }
    if (!keep_warm && !disable_voice_processing(stream)) {
        return false;
    }
    stream->drain_started = false;
    if (keep_warm) {
        stream->started.store(false, std::memory_order_release);
        stream->tap_context.reset();
        stream->paused = true;
    } else {
        release_stopped_graph(stream, flags, true);
    }
    return true;
}

bool stop_stream_locked(vm_audio_stream *stream) {
    if (stream->stop_completed) {
        return true;
    }
    if (stream->use_hal) {
        abort_drain_locked(stream);
        uint32_t flags = 0;
        return finish_drain_locked(stream, false, flags);
    }
    if (stream->drain_started) {
        abort_drain_locked(stream);
        uint32_t flags = 0;
        return finish_drain_locked(stream, false, flags);
    }
    const std::shared_ptr<RealtimeTapContext> tap_context = stream->tap_context;
    if (tap_context != nullptr) {
        tap_context->accepting.store(false, std::memory_order_seq_cst);
    }
    stream->pcm_queue->begin_legacy_shutdown();
    AVAudioInputNode *input_node = stream->input_node;
    AVAudioEngine *engine = stream->engine;
    if (input_node != nil && stream->started.load(std::memory_order_acquire)) {
        @try {
            [input_node removeTapOnBus:0];
            stream->tap_needs_removal = false;
        } @catch (NSException *exception) {
            (void)exception;
            record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_REMOVE_TAP_FAILED);
        }
    }
    uint32_t flags = 0;
    @try {
        [engine stop];
        if (!engine.isRunning) {
            flags |= VM_AUDIO_CLEANUP_ENGINE_STOPPED;
        }
    } @catch (NSException *exception) {
        (void)exception;
        record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_ENGINE_STOP_FAILED);
    }
    stop_accepting_tap_callbacks(tap_context);
    if (tap_context != nullptr) {
        stream->first_tap_latency_ns.store(
            tap_context->first_tap_latency_ns.load(std::memory_order_acquire),
            std::memory_order_release
        );
    }
    if (stream->raw_queue != nullptr) {
        stream->raw_queue->end();
    }
    try {
        if (stream->worker.joinable()) {
            stream->worker.join();
        } else {
            stream->pcm_queue->end();
        }
    } catch (...) {
        // A joinable std::thread must never reach its destructor. Keep the
        // stream allocated so a later stop can retry instead of crashing or
        // detaching a worker that still references its state.
        return false;
    }
    flags |= VM_AUDIO_CLEANUP_CALLBACKS_SILENT | VM_AUDIO_CLEANUP_WORKER_EXITED;
    if (!stream->tap_needs_removal) flags |= VM_AUDIO_CLEANUP_TAP_REMOVED;
    const bool voice_disabled = disable_voice_processing(stream);
    // Preserve evidence for a later checked finish after a legacy startup
    // failure, while retaining the legacy stop result.
    release_stopped_graph(stream, flags, flags == VM_AUDIO_CLEANUP_ALL && voice_disabled);
    return true;
}

}  // namespace

extern "C" {

uint32_t vm_audio_abi_version(void) {
    return kABIVersion;
}

uint64_t vm_audio_route_epoch(void) {
    try {
        static const RouteListener listener;
        return listener.epoch();
    } catch (...) {
        return 0;
    }
}

bool vm_audio_route_matches(vm_audio_stream *stream) {
    if (stream == nullptr || stream->route_uid.length == 0 || stream->route_channels == 0) {
        return false;
    }
    if (stream->configuration->changed.load(std::memory_order_acquire)) {
        return false;
    }
    return run_abi_guarded([&]() -> int32_t {
        @autoreleasepool {
            const AudioDeviceID device = stream->selected_device == kAudioObjectUnknown
                ? default_input_device() : stream->selected_device;
            if (device == kAudioObjectUnknown || !device_is_alive(device)) {
                return 0;
            }
            if (![stream->route_uid isEqualToString:device_string(device, kAudioDevicePropertyDeviceUID)] ||
                input_channel_count(device) != stream->route_channels) {
                return 0;
            }
            if (stream->route_sample_rate > 0.0) {
                const double live_rate = device_nominal_sample_rate(device);
                if (!std::isfinite(live_rate) ||
                    std::abs(live_rate - stream->route_sample_rate) >= 1.0e-3) {
                    return 0;
                }
            }
            return 1;
        }
    }, nullptr, 0) == 1;
}

vm_audio_wake *vm_audio_wake_create(vm_audio_stream *stream) {
    return stream == nullptr ? nullptr : new (std::nothrow) vm_audio_wake{stream->pcm_queue->wake};
}

void vm_audio_wake_signal(vm_audio_wake *wake) {
    if (wake != nullptr) wake->state->signal();
}

void vm_audio_wake_destroy(vm_audio_wake *wake) {
    delete wake;
}

uint64_t vm_audio_wake_tap_age_ns(const vm_audio_wake *wake) {
    if (wake == nullptr) return UINT64_MAX;
    const auto last = wake->state->last_tap_ns.load(std::memory_order_acquire);
    if (last == 0) return UINT64_MAX;
    const auto now = monotonic_now_ns();
    return now >= last ? now - last : 0;
}

void vm_audio_enable_two_phase(vm_audio_stream *stream) {
    if (stream != nullptr && !stream->started.load(std::memory_order_acquire)) {
        stream->two_phase = true;
    }
}

void vm_audio_enable_pcm_rms(vm_audio_stream *stream) {
    if (stream != nullptr && !stream->started.load(std::memory_order_acquire)) {
        stream->pcm_rms = true;
    }
}

int32_t vm_audio_list_devices(char *json_buffer, size_t capacity) {
    if (json_buffer == nullptr || capacity == 0) return -1;
    return run_abi_guarded([&]() -> int32_t {
        @autoreleasepool {
            NSData *data = [NSJSONSerialization dataWithJSONObject:input_devices() options:0 error:nil];
            if (data == nil || data.length >= capacity) return -1;
            std::memcpy(json_buffer, data.bytes, data.length);
            json_buffer[data.length] = '\0';
            return 0;
        }
    }, json_buffer, capacity);
}

int32_t vm_audio_microphone_authorization(void) {
    return run_abi_guarded([]() -> int32_t {
        return static_cast<int32_t>([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio]);
    }, nullptr, 0);
}

static const char *microphone_mode_label(AVCaptureMicrophoneMode mode) noexcept
    API_AVAILABLE(macos(12.0)) {
    switch (mode) {
        case AVCaptureMicrophoneModeStandard:
            return "standard";
        case AVCaptureMicrophoneModeWideSpectrum:
            return "wide_spectrum";
        case AVCaptureMicrophoneModeVoiceIsolation:
            return "voice_isolation";
        default:
            return "unavailable";
    }
}

int32_t vm_audio_microphone_modes(
    char *preferred_buffer,
    size_t preferred_capacity,
    char *active_buffer,
    size_t active_capacity
) {
    if ((preferred_buffer == nullptr && preferred_capacity > 0) ||
        (active_buffer == nullptr && active_capacity > 0) ||
        (preferred_buffer != nullptr && preferred_capacity == 0) ||
        (active_buffer != nullptr && active_capacity == 0)) {
        return -1;
    }
    return run_abi_guarded([&]() -> int32_t {
        const char *preferred = "unavailable";
        const char *active = "unavailable";
        if (@available(macOS 12.0, *)) {
            preferred = microphone_mode_label([AVCaptureDevice preferredMicrophoneMode]);
            active = microphone_mode_label([AVCaptureDevice activeMicrophoneMode]);
        }
        if (preferred_buffer != nullptr) {
            const size_t len = std::strlen(preferred);
            if (len >= preferred_capacity) return -1;
            std::memcpy(preferred_buffer, preferred, len + 1);
        }
        if (active_buffer != nullptr) {
            const size_t len = std::strlen(active);
            if (len >= active_capacity) return -1;
            std::memcpy(active_buffer, active, len + 1);
        }
        return 0;
    }, nullptr, 0);
}

int32_t vm_audio_test_downmix(const float *const *channels, uint32_t channel_count,
                            uint32_t frames, float *destination) {
    if (channels == nullptr || destination == nullptr || channel_count < 1 || channel_count > 3 ||
        frames == 0 || frames > kMaximumNativeBufferFrames) return -1;
    for (uint32_t c = 0; c < channel_count; ++c) if (channels[c] == nullptr) return -1;
    return run_abi_guarded([&]() -> int32_t {
        std::vector<double> scratch(3 * static_cast<size_t>(frames));
        coherent_downmix(channels, channel_count, frames, destination, scratch.data());
        return 0;
    }, nullptr, 0);
}

vm_audio_stream *vm_audio_create(
    int32_t target_sample_rate,
    uint32_t block_frames,
    uint32_t queue_blocks,
    bool automatic_gain,
    float software_gain,
    bool highpass_enabled,
    float highpass_frequency,
    bool soft_limiter,
    char *error_buffer,
    size_t error_capacity
) {
    write_error(error_buffer, error_capacity, "");
    if (target_sample_rate < kMinimumSampleRate ||
        target_sample_rate > kMaximumSampleRate || block_frames == 0 ||
        block_frames > kMaximumBlockFrames) {
        write_error(error_buffer, error_capacity, "Invalid native audio format");
        return nullptr;
    }
    if (queue_blocks < kMinimumQueueBlocks || queue_blocks > kMaximumQueueBlocks) {
        write_error(error_buffer, error_capacity, "Invalid native audio queue size");
        return nullptr;
    }
    try {
        return new vm_audio_stream(
            target_sample_rate,
            block_frames,
            queue_blocks,
            automatic_gain,
            software_gain,
            highpass_enabled,
            highpass_frequency,
            soft_limiter
        );
    } catch (const std::exception &exception) {
        write_error(error_buffer, error_capacity, exception.what());
    } catch (...) {
        write_error(error_buffer, error_capacity, "Native audio allocation failed");
    }
    return nullptr;
}

vm_audio_stream *vm_audio_create_configured(
    int32_t target_sample_rate, uint32_t block_frames, uint32_t queue_blocks,
    bool automatic_gain, float software_gain, bool highpass_enabled,
    float highpass_frequency, bool soft_limiter, bool voice_processing,
    const char *input_device, uint32_t capture_channels,
    char *error_buffer, size_t error_capacity
) {
    vm_audio_stream *result = nullptr;
    const int32_t code = run_abi_guarded([&]() -> int32_t {
        if (capture_channels < 1 || capture_channels > 3) {
            write_error(error_buffer, error_capacity, "Capture channels must be between 1 and 3");
            return -1;
        }
        // Allocate the ObjC string before taking ownership of a C++ stream.
        NSString *device = input_device == nullptr ? nil : [NSString stringWithUTF8String:input_device];
        if (input_device != nullptr && device == nil) return -1;
        result = vm_audio_create(target_sample_rate, block_frames, queue_blocks,
            automatic_gain && voice_processing, software_gain, highpass_enabled,
            highpass_frequency, soft_limiter, error_buffer, error_capacity);
        if (result == nullptr) return -1;
        result->voice_processing = voice_processing;
        result->input_device = device;
        result->capture_channels = capture_channels;
        return 0;
    }, error_buffer, error_capacity);
    return code == 0 ? result : nullptr;
}

int32_t vm_audio_prepare(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
) {
    write_error(error_buffer, error_capacity, "");
    if (stream == nullptr) {
        write_error(error_buffer, error_capacity, "Native audio handle is null");
        return -1;
    }
    return run_abi_guarded(
        [&]() -> int32_t {
            std::lock_guard<std::mutex> lifecycle_guard(stream->lifecycle_mutex);
            if (stream->started.load(std::memory_order_acquire) || stream->paused) {
                return 0;
            }
            if (stream->hal_standby || stream->hal_proc_id != nullptr) {
                write_error(
                    error_buffer,
                    error_capacity,
                    "Standby stream must be promoted or released before prepare"
                );
                return -1;
            }
            if (stream->stop_completed) {
                write_error(
                    error_buffer,
                    error_capacity,
                    "A stopped native audio stream cannot be restarted"
                );
                return -1;
            }
            stream->start_time_ns.store(monotonic_now_ns(), std::memory_order_release);
            stream->first_tap_latency_ns.store(0, std::memory_order_release);
            stream->first_pcm_latency_ns.store(0, std::memory_order_release);

            const int32_t result = run_abi_guarded(
                [&]() -> int32_t {
                    if (@available(macOS 10.15, *)) {
                        @autoreleasepool {
                            if (!stream->voice_processing) {
                                AudioDeviceID device = kAudioObjectUnknown;
                                bool explicit_device = false;
                                if (!resolve_input_device(stream->input_device, device, explicit_device)) {
                                    if (explicit_device) {
                                        write_error(error_buffer, error_capacity, "Selected input device is unavailable");
                                        return -1;
                                    }
                                } else {
                                    const HalInputFormat fmt = read_hal_input_format(device, stream->capture_channels);
                                    if (fmt.supported) {
                                        if (!prepare_hal_buffers_locked(
                                                stream, device, explicit_device, fmt, 0,
                                                error_buffer, error_capacity)) {
                                            return -1;
                                        }
                                        stream->paused = true;
                                        return 0;
                                    }
                                }
                            }
                            AVAudioEngine *engine = [[AVAudioEngine alloc] init];
                            AVAudioInputNode *input_node = engine.inputNode;
                            if (engine == nil || input_node == nil) {
                                write_error(
                                    error_buffer,
                                    error_capacity,
                                    "AVAudioEngine input is unavailable"
                                );
                                return -1;
                            }
                            // Retain partial state immediately so the unified
                            // cleanup path can undo every later failure.
                            stream->engine = engine;
                            stream->input_node = input_node;

                            NSError *voice_error = nil;
                            if (stream->voice_processing &&
                                ![input_node setVoiceProcessingEnabled:YES error:&voice_error]) {
                                write_error(
                                    error_buffer,
                                    error_capacity,
                                    voice_error.localizedDescription ?:
                                        @"Voice processing could not be enabled"
                                );
                                return -1;
                            }
                            if (stream->voice_processing) {
                                if (![input_node respondsToSelector:@selector(setVoiceProcessingAGCEnabled:)] ||
                                    ![input_node respondsToSelector:@selector(isVoiceProcessingAGCEnabled)]) {
                                    write_error(error_buffer, error_capacity, "Apple AGC controls are unavailable");
                                    return -1;
                                }
                                input_node.voiceProcessingAGCEnabled = stream->automatic_gain;
                                if (input_node.isVoiceProcessingAGCEnabled != stream->automatic_gain) {
                                    write_error(error_buffer, error_capacity, "Apple AGC state mismatch");
                                    return -1;
                                }
                            }
                            AudioDeviceID route_device = default_input_device();
                            if (stream->input_device.length > 0) {
                                AudioDeviceID selected = kAudioObjectUnknown;
                                for (NSDictionary *device in input_devices()) {
                                    if ([device[@"uid"] isEqual:stream->input_device] ||
                                        [device[@"name"] isEqual:stream->input_device]) {
                                        selected = [device[@"index"] unsignedIntValue];
                                        break;
                                    }
                                }
                                if (!select_input_device(stream, selected, route_device, [&](AudioDeviceID device) {
                                    return AudioUnitSetProperty(input_node.audioUnit,
                                        kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global,
                                        0, &device, sizeof(device));
                                })) {
                                    write_error(error_buffer, error_capacity, "Selected input device is unavailable");
                                    return -1;
                                }
                            }
                            if (route_device != kAudioObjectUnknown) {
                                stream->route_uid = device_string(route_device, kAudioDevicePropertyDeviceUID);
                                stream->route_channels = input_channel_count(route_device);
                            }

                            observe_configuration_changes(stream);
                            AVAudioFormat *hardware_format =
                                [input_node outputFormatForBus:0];
                            stream->prepared_tap_format = hardware_format;
                            stream->tap_access.emplace();
                            const double source_rate = hardware_format.sampleRate;
                            if (!std::isfinite(source_rate) || source_rate <= 0.0 ||
                                hardware_format.channelCount == 0) {
                                write_error(
                                    error_buffer,
                                    error_capacity,
                                    "Voice processing returned an invalid format"
                                );
                                return -1;
                            }
                            const double estimated_native_frames =
                                static_cast<double>(stream->block_frames) *
                                source_rate /
                                static_cast<double>(stream->target_sample_rate);
                            if (!std::isfinite(estimated_native_frames) ||
                                estimated_native_frames < 1.0 ||
                                estimated_native_frames >
                                    static_cast<double>(kMaximumNativeBufferFrames)) {
                                write_error(
                                    error_buffer,
                                    error_capacity,
                                    "Native audio buffer size is outside safe bounds"
                                );
                                return -1;
                            }
                            const uint32_t native_buffer_frames =
                                static_cast<uint32_t>(std::llround(
                                    estimated_native_frames
                                ));
                            stream->tap_channels =
                                std::min(stream->capture_channels, hardware_format.channelCount);
                            const auto budget = raw_queue_budget(
                                source_rate, native_buffer_frames, stream->tap_channels);
                            const uint32_t raw_capacity = budget.max_block_frames;
                            stream->native_buffer_frames = native_buffer_frames;
                            stream->raw_capacity = raw_capacity;
                            AVAudioFormat *source_format = [[AVAudioFormat alloc]
                                initStandardFormatWithSampleRate:source_rate channels:1];
                            const bool same_rate =
                                std::abs(source_rate - stream->target_sample_rate) < 1.0e-3;
                            AVAudioConverter *converter = nil;
                            AVAudioPCMBuffer *converter_output = nil;
                            if (!same_rate) {
                                AVAudioFormat *target_format = [[AVAudioFormat alloc]
                                    initStandardFormatWithSampleRate:stream->target_sample_rate channels:1];
                                converter = [[AVAudioConverter alloc]
                                    initFromFormat:source_format toFormat:target_format];
                                converter.sampleRateConverterQuality = AVAudioQualityHigh;
                                converter_output = [[AVAudioPCMBuffer alloc]
                                    initWithPCMFormat:target_format
                                    frameCapacity:std::max<uint32_t>(stream->block_frames * 4, 4096)];
                            }
                            AVAudioPCMBuffer *converter_input = [[AVAudioPCMBuffer alloc]
                                initWithPCMFormat:source_format frameCapacity:raw_capacity];
                            if (converter_input == nil ||
                                (!same_rate && (converter == nil || converter_output == nil))) {
                                write_error(
                                    error_buffer,
                                    error_capacity,
                                    "Native converter buffers could not be allocated"
                                );
                                return -1;
                            }

                            stream->raw_queue = std::make_unique<RawQueue>(budget, stream->tap_channels);
                            stream->converter = converter;
                            stream->converter_input = converter_input;
                            stream->converter_output = converter_output;
                            stream->source_sample_rate.store(
                                source_rate,
                                std::memory_order_release
                            );
                            stream->observed_agc.store(
                                stream->voice_processing && input_node.isVoiceProcessingAGCEnabled,
                                std::memory_order_release
                            );
                            if (route_device != kAudioObjectUnknown) {
                                stream->route_sample_rate = device_nominal_sample_rate(route_device);
                            }
                            [engine prepare];
                            stream->engine_prepared = true;
                            // Prepare only: no tap, worker or running input unit.
                            // Capture starts explicitly in vm_audio_resume.
                            stream->paused = true;
                            return 0;
                        }
                    }
                    write_error(
                        error_buffer,
                        error_capacity,
                        "macOS 10.15 or newer is required"
                    );
                    return -1;
                },
                error_buffer,
                error_capacity
            );
            if (result != 0 && !stop_stream_locked(stream)) {
                write_error(
                    error_buffer,
                    error_capacity,
                    "Native audio startup cleanup failed"
                );
            }
            return result;
        },
        error_buffer,
        error_capacity
    );
}

int32_t vm_audio_start(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
) {
    const int32_t prepared = vm_audio_prepare(stream, error_buffer, error_capacity);
    if (prepared != 0) {
        return prepared;
    }
    return vm_audio_resume(stream, error_buffer, error_capacity);
}

int32_t vm_audio_read(
    vm_audio_stream *stream,
    int16_t *destination,
    uint32_t destination_frames,
    uint32_t *out_frames,
    float *out_rms,
    uint32_t timeout_ms,
    char *error_buffer,
    size_t error_capacity
) {
    write_error(error_buffer, error_capacity, "");
    if (stream == nullptr || destination == nullptr || out_frames == nullptr ||
        out_rms == nullptr) {
        write_error(error_buffer, error_capacity, "Invalid native audio read arguments");
        return VM_AUDIO_READ_ERROR;
    }
    uint32_t frames = 0;
    float rms = 0.0F;
    const auto state = stream->pcm_queue->pop(
        destination,
        destination_frames,
        frames,
        rms,
        timeout_ms
    );
    if (state == PCMQueue::ReadState::Timeout) {
        return VM_AUDIO_READ_TIMEOUT;
    }
    if (state == PCMQueue::ReadState::End) {
        if (stream->pcm_queue->draining()) {
            stream->drain_end_read = true;
        }
        return VM_AUDIO_READ_END;
    }
    if (state == PCMQueue::ReadState::DestinationTooSmall) {
        *out_frames = frames;
        write_error(
            error_buffer,
            error_capacity,
            "Native audio destination buffer is too small"
        );
        return VM_AUDIO_READ_ERROR;
    }
    *out_frames = frames;
    *out_rms = rms;
    return VM_AUDIO_READ_DATA;
}

int32_t vm_audio_begin_drain(vm_audio_stream_t *stream, int32_t keep_warm) {
    if (stream == nullptr) return -1;
    return run_abi_guarded([&]() -> int32_t {
        std::lock_guard lifecycle_guard(stream->lifecycle_mutex);
        if (!stream->started.load(std::memory_order_acquire) || stream->drain_started) {
            return -1;
        }
        stream->pcm_queue->close_input(
            stream->tap_context.get(), stream->raw_queue.get(), false, stream->hal_context.get());
        stream->drain_started = true;
        stream->drain_keep_warm = keep_warm != 0;
        return 0;
    }, nullptr, 0);
}

int32_t vm_audio_finish_drain(
    vm_audio_stream_t *stream, int32_t keep_warm, uint32_t *cleanup_flags_out
) {
    uint32_t flags = 0;
    const int32_t result = run_abi_guarded([&]() -> int32_t {
        if (stream == nullptr) return -1;
        std::lock_guard lifecycle_guard(stream->lifecycle_mutex);
        if (keep_warm != 0) {
            if (!stream->drain_started || !stream->drain_end_read ||
                !stream->drain_keep_warm || stream->pcm_queue->aborted()) {
                return -1;
            }
        } else {
            if (stream->stop_completed) {
                flags = stream->terminal_cleanup_flags;
                return stream->terminal_cleanup_ok ? 0 : -1;
            }
            abort_drain_locked(stream);
        }
        if (!finish_drain_locked(stream, keep_warm != 0, flags)) {
            // A partial cleanup can only be retried cold.
            if (keep_warm != 0) abort_drain_locked(stream);
            return -1;
        }
        return 0;
    }, nullptr, 0);
    if (cleanup_flags_out != nullptr) *cleanup_flags_out = flags;
    return result;
}

int32_t vm_audio_frame_stats(const vm_audio_stream_t *stream, vm_audio_frame_stats_t *out) {
    if (stream == nullptr || out == nullptr) return -1;
    const auto &raw = stream->raw_queue;
    *out = {
        raw == nullptr ? 0 : raw->accepted.load(std::memory_order_relaxed),
        stream->pcm_queue->drained.load(std::memory_order_relaxed),
        stream->pcm_queue->discarded.load(std::memory_order_relaxed),
        raw == nullptr ? 0 : raw->rejected.load(std::memory_order_relaxed),
    };
    return 0;
}

int32_t vm_audio_stop(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
) {
    write_error(error_buffer, error_capacity, "");
    if (stream == nullptr) {
        return 0;
    }
    return run_abi_guarded(
        [&]() -> int32_t {
            std::lock_guard<std::mutex> lifecycle_guard(stream->lifecycle_mutex);
            if (!stop_stream_locked(stream)) {
                write_error(
                    error_buffer,
                    error_capacity,
                    stream->drain_started
                        ? "Native audio cleanup could not complete"
                        : "Native audio worker could not be joined"
                );
                return -1;
            }
            return 0;
        },
        error_buffer,
        error_capacity
    );
}

int32_t vm_audio_pause(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
) {
    write_error(error_buffer, error_capacity, "");
    if (stream == nullptr) {
        write_error(error_buffer, error_capacity, "Native audio handle is null");
        return -1;
    }
    return run_abi_guarded(
        [&]() -> int32_t {
            std::lock_guard<std::mutex> lifecycle_guard(stream->lifecycle_mutex);
            if (stream->stop_completed || stream->drain_started || !pause_session_locked(stream)) {
                write_error(error_buffer, error_capacity, "Native audio session could not pause");
                return -1;
            }
            return 0;
        },
        error_buffer,
        error_capacity
    );
}

int32_t vm_audio_resume(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
) {
    write_error(error_buffer, error_capacity, "");
    if (stream == nullptr) {
        write_error(error_buffer, error_capacity, "Native audio handle is null");
        return -1;
    }
    return run_abi_guarded(
        [&]() -> int32_t {
            std::lock_guard<std::mutex> lifecycle_guard(stream->lifecycle_mutex);
            if (stream->drain_started) {
                write_error(error_buffer, error_capacity, "Native audio drain is unfinished");
                return -1;
            }
            if (stream->started.load(std::memory_order_acquire)) {
                return 0;
            }
            if (stream->stop_completed || !stream->paused) {
                write_error(error_buffer, error_capacity, "Native audio stream is not resumable");
                return -1;
            }
            const int32_t resume_result = run_abi_guarded(
                [&]() -> int32_t {
                    return install_session_locked(
                        stream,
                        error_buffer,
                        error_capacity
                    ) ? 0 : -1;
                },
                error_buffer,
                error_capacity
            );
            if (resume_result != 0) {
                if (stream->two_phase && stream->worker.joinable()) {
                    // Return to the reader before joining a worker that may be
                    // blocked behind full PCM slots. Quiesce callbacks so frame
                    // stats can prove whether retrying would abandon input.
                    stream->pcm_queue->close_input(
                        stream->tap_context.get(),
                        stream->raw_queue.get(),
                        false,
                        stream->hal_context.get()
                    );
                    stream->drain_started = true;
                    stream->drain_keep_warm = false;
                    if (stream->use_hal) {
                        if (stream->hal_proc_id != nullptr) {
                            (void)AudioDeviceStop(stream->hal_device, stream->hal_proc_id);
                        }
                        // Wait for any admitted HAL callback to finish publishing
                        // before returning so frame_stats reflects all admitted
                        // frames (bounded by the helper supervisor watchdog).
                        if (stop_accepting_hal_callbacks(stream->hal_context) &&
                            stream->raw_queue != nullptr) {
                            stream->raw_queue->end();
                        }
                    } else {
                        stop_accepting_tap_callbacks(stream->tap_context);
                    }
                } else {
                    pause_session_locked(stream);
                }
                return -1;
            }
            return 0;
        },
        error_buffer,
        error_capacity
    );
}

void vm_audio_destroy(vm_audio_stream *stream) {
    if (stream == nullptr) {
        return;
    }
    // Destruction is intentionally conditional. If cleanup cannot prove that
    // callbacks and the worker have stopped, leaking the opaque handle is
    // safer than deleting memory still referenced by native threads.
    if (vm_audio_stop(stream, nullptr, 0) == 0) {
        delete stream;
    }
}

void vm_audio_set_dsp(
    vm_audio_stream *stream,
    float software_gain,
    bool highpass_enabled,
    float highpass_frequency,
    bool soft_limiter
) {
    if (stream == nullptr) {
        return;
    }
    stream->dsp.store(
        DspSnapshot{software_gain, highpass_enabled, highpass_frequency, soft_limiter}.pack(),
        std::memory_order_release
    );
}

void vm_audio_set_noise_gate(
    vm_audio_stream *stream,
    bool enabled,
    float threshold_db
) {
    if (stream == nullptr) {
        return;
    }
    stream->noise_gate_dsp.store(
        NoiseGateSnapshot{
            enabled,
            NoiseGateSnapshot::sanitize_threshold_db(threshold_db),
        }.pack(),
        std::memory_order_release
    );
}

double vm_audio_source_sample_rate(vm_audio_stream *stream) {
    return stream == nullptr
        ? 0.0
        : stream->source_sample_rate.load(std::memory_order_acquire);
}

bool vm_audio_agc_enabled(vm_audio_stream *stream) {
    return stream != nullptr
        && stream->observed_agc.load(std::memory_order_acquire);
}

uint64_t vm_audio_dropped_blocks(vm_audio_stream *stream) {
    if (stream == nullptr) {
        return 0;
    }
    const uint64_t raw = stream->raw_queue == nullptr
        ? 0
        : stream->raw_queue->dropped();
    return raw + stream->pcm_queue->dropped();
}

uint64_t vm_audio_runtime_fault_count(vm_audio_stream *stream) {
    return stream == nullptr
        ? 0
        : stream->runtime_fault_count.load(std::memory_order_acquire);
}

int32_t vm_audio_runtime_fault_code(vm_audio_stream *stream) {
    return stream == nullptr
        ? VM_AUDIO_RUNTIME_FAULT_NONE
        : stream->runtime_fault_code.load(std::memory_order_acquire);
}

uint32_t vm_audio_take_discontinuity(vm_audio_stream_t *stream) {
    return stream == nullptr ? 0 :
        stream->configuration->discontinuities.exchange(0, std::memory_order_acq_rel);
}

uint64_t vm_audio_first_tap_latency_ns(vm_audio_stream *stream) {
    if (stream == nullptr) {
        return 0;
    }
    if (stream->hal_context != nullptr) {
        return stream->hal_context->first_tap_latency_ns.load(
            std::memory_order_acquire
        );
    }
    if (stream->tap_context != nullptr) {
        return stream->tap_context->first_tap_latency_ns.load(
            std::memory_order_acquire
        );
    }
    return stream->first_tap_latency_ns.load(std::memory_order_acquire);
}

uint64_t vm_audio_first_pcm_latency_ns(vm_audio_stream *stream) {
    return stream == nullptr
        ? 0
        : stream->first_pcm_latency_ns.load(std::memory_order_acquire);
}

int32_t vm_audio_device_standby_eligible(
    const char *input_device,
    char *reason_buffer,
    size_t reason_capacity
) {
    write_error(reason_buffer, reason_capacity, "");
    return run_abi_guarded([&]() -> int32_t {
        @autoreleasepool {
            NSString *requested = (input_device == nullptr || input_device[0] == '\0')
                ? nil : [NSString stringWithUTF8String:input_device];
            if (input_device != nullptr && input_device[0] != '\0' && requested == nil) {
                write_error(reason_buffer, reason_capacity, "invalid_device_name");
                return -1;
            }
            const char *reason = "";
            const int32_t eligible = evaluate_standby_eligibility(requested, &reason);
            write_error(reason_buffer, reason_capacity, reason);
            return eligible;
        }
    }, reason_buffer, reason_capacity);
}

int32_t vm_audio_enter_standby(
    vm_audio_stream *stream,
    uint32_t preroll_ms,
    char *error_buffer,
    size_t error_capacity
) {
    write_error(error_buffer, error_capacity, "");
    if (stream == nullptr) {
        write_error(error_buffer, error_capacity, "Native audio handle is null");
        return -1;
    }
    return run_abi_guarded([&]() -> int32_t {
        std::lock_guard<std::mutex> lifecycle_guard(stream->lifecycle_mutex);
        if (stream->hal_standby && stream->hal_proc_id != nullptr &&
            !stream->configuration->changed.load(std::memory_order_acquire)) {
            return 0;
        }
        if (stream->started.load(std::memory_order_acquire) || stream->stop_completed) {
            write_error(error_buffer, error_capacity, "Stream is not eligible to enter standby");
            return -1;
        }
        if (stream->hal_proc_id != nullptr || stream->hal_standby) {
            // An existing standby IOProc was invalidated (e.g. route change).
            // Verify full teardown before replacing buffers or hal_context.
            uint32_t teardown_flags = 0;
            if (!stop_hal_ioproc_locked(stream, teardown_flags)) {
                write_error(error_buffer, error_capacity, "Previous standby teardown failed");
                return -1;
            }
            if (stream->standby_ring != nullptr) stream->standby_ring->wipe();
            stream->hal_context.reset();
            stream->hal_standby = false;
        }
        if (stream->voice_processing) {
            write_error(error_buffer, error_capacity, "voice_processing");
            return 1;
        }
        @autoreleasepool {
            AudioDeviceID device = kAudioObjectUnknown;
            bool explicit_device = false;
            if (!resolve_input_device(stream->input_device, device, explicit_device)) {
                write_error(error_buffer, error_capacity, "device_unavailable");
                return 1;
            }
            const char *reason = "";
            if (evaluate_standby_eligibility_for_device(device, &reason) != 1) {
                write_error(error_buffer, error_capacity, reason);
                return 1;
            }
            const HalInputFormat fmt = read_hal_input_format(device, stream->capture_channels);
            if (!fmt.supported) {
                write_error(error_buffer, error_capacity, "unsupported_format");
                return 1;
            }
            const uint32_t clamped_preroll = std::clamp<uint32_t>(preroll_ms == 0 ? 150 : preroll_ms, 50, 500);
            if (!prepare_hal_buffers_locked(
                    stream, device, explicit_device, fmt, clamped_preroll,
                    error_buffer, error_capacity)) {
                stop_stream_locked(stream);
                return -1;
            }
            stream->hal_context = std::make_shared<HalCaptureContext>(
                stream->raw_queue.get(),
                stream->standby_ring.get(),
                stream->pcm_queue->wake,
                stream->configuration,
                stream->tap_channels,
                stream->hal_interleaved,
                HalPhase::Idle
            );
            AudioDeviceIOProcID proc_id = nullptr;
            const OSStatus create_st = AudioDeviceCreateIOProcID(
                device, hal_ioproc_callback, stream->hal_context.get(), &proc_id);
            if (create_st != noErr || proc_id == nullptr) {
                write_error(error_buffer, error_capacity, "CoreAudio HAL standby IOProc creation failed");
                stop_stream_locked(stream);
                return -1;
            }
            stream->hal_proc_id = proc_id;
            stream->tap_needs_removal = true;
            const OSStatus start_st = AudioDeviceStart(device, proc_id);
            if (start_st != noErr) {
                write_error(error_buffer, error_capacity, "CoreAudio HAL standby failed to start");
                stop_stream_locked(stream);
                return -1;
            }
            stream->hal_standby = true;
            stream->paused = false;
            return 0;
        }
    }, error_buffer, error_capacity);
}

int32_t vm_audio_promote_standby(
    vm_audio_stream *stream,
    bool include_preroll,
    char *error_buffer,
    size_t error_capacity
) {
    write_error(error_buffer, error_capacity, "");
    if (stream == nullptr) {
        write_error(error_buffer, error_capacity, "Native audio handle is null");
        return -1;
    }
    return run_abi_guarded([&]() -> int32_t {
        std::lock_guard<std::mutex> lifecycle_guard(stream->lifecycle_mutex);
        if (!stream->use_hal || !stream->hal_standby ||
            stream->hal_proc_id == nullptr || stream->hal_context == nullptr ||
            stream->started.load(std::memory_order_acquire) ||
            stream->stop_completed || stream->drain_started) {
            write_error(error_buffer, error_capacity, "Standby audio stream is not active");
            return -1;
        }
        if (stream->configuration->changed.load(std::memory_order_acquire) ||
            !device_is_alive(stream->hal_device)) {
            record_runtime_fault(stream, VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE);
            write_error(error_buffer, error_capacity, "Standby audio route changed");
            return -1;
        }
        const uint64_t last_cb = stream->hal_context->last_callback_ns.load(std::memory_order_acquire);
        const uint64_t now = monotonic_now_ns();
        if (last_cb != 0 && now > last_cb && (now - last_cb) > 1'500'000'000ULL) {
            write_error(error_buffer, error_capacity, "Standby audio callbacks stalled");
            return -1;
        }
        stream->start_time_ns.store(now, std::memory_order_release);
        stream->first_tap_latency_ns.store(0, std::memory_order_release);
        stream->first_pcm_latency_ns.store(0, std::memory_order_release);
        stream->preroll_frames.store(0, std::memory_order_release);
        stream->pending_frames = 0;
        stream->first_pcm_published = false;
        stream->highpass_filter.reset();
        stream->noise_gate.reset();
        stream->dynamics.reset();
        [stream->converter reset];
        stream->pcm_queue->reset_keep_wake(stream->two_phase);
        stream->raw_queue->reset();
        stream->drain_end_read = false;

        stream->hal_context->start_time_ns.store(now, std::memory_order_release);
        stream->hal_context->first_tap_latency_ns.store(0, std::memory_order_release);
        stream->hal_context->include_preroll.store(include_preroll, std::memory_order_release);
        stream->hal_context->preroll_ready.store(false, std::memory_order_release);
        stream->hal_context->frozen_preroll_frames.store(0, std::memory_order_release);

        stream->consume_preroll = true;
        stream->started.store(true, std::memory_order_release);
        stream->hal_standby = false;
        stream->paused = false;
        stream->worker = std::thread(worker_main, stream, stream->raw_capacity);

        uint32_t expected = static_cast<uint32_t>(HalPhase::Idle);
        if (!stream->hal_context->phase.compare_exchange_strong(
                expected,
                static_cast<uint32_t>(HalPhase::PromoteRequested),
                std::memory_order_seq_cst)) {
            abort_drain_locked(stream);
            uint32_t flags = 0;
            finish_drain_locked(stream, false, flags);
            write_error(error_buffer, error_capacity, "Standby audio stream could not promote");
            return -1;
        }
        return 0;
    }, error_buffer, error_capacity);
}

int32_t vm_audio_release_standby(
    vm_audio_stream *stream,
    uint32_t *cleanup_flags_out
) {
    uint32_t flags = 0;
    const int32_t result = run_abi_guarded([&]() -> int32_t {
        if (stream == nullptr) return -1;
        std::lock_guard<std::mutex> lifecycle_guard(stream->lifecycle_mutex);
        if (stream->stop_completed) {
            flags = stream->terminal_cleanup_flags;
            return stream->terminal_cleanup_ok ? 0 : -1;
        }
        abort_drain_locked(stream);
        return finish_drain_locked(stream, false, flags) ? 0 : -1;
    }, nullptr, 0);
    if (cleanup_flags_out != nullptr) *cleanup_flags_out = flags;
    return result;
}

bool vm_audio_standby_healthy(const vm_audio_stream *stream) {
    if (stream == nullptr || !stream->use_hal || !stream->hal_standby ||
        stream->hal_proc_id == nullptr || stream->hal_context == nullptr ||
        stream->stop_completed) {
        return false;
    }
    if (stream->configuration->changed.load(std::memory_order_acquire)) {
        return false;
    }
    if (!device_is_alive(stream->hal_device)) {
        return false;
    }
    const uint64_t last_cb = stream->hal_context->last_callback_ns.load(std::memory_order_acquire);
    if (last_cb == 0) {
        return true; // Still warming first hardware quantum.
    }
    const uint64_t now = monotonic_now_ns();
    return !(now > last_cb && (now - last_cb) > 1'500'000'000ULL);
}

uint64_t vm_audio_preroll_frames(const vm_audio_stream *stream) {
    if (stream == nullptr) return 0;
    return stream->preroll_frames.load(std::memory_order_acquire);
}

int32_t vm_audio_test_process(
    const float *source,
    uint32_t frames,
    float software_gain,
    bool soft_limiter,
    int16_t *destination,
    float *out_rms
) {
    if (source == nullptr || destination == nullptr || out_rms == nullptr ||
        frames == 0 || frames > kMaximumBlockFrames) {
        return -1;
    }
    try {
        std::vector<float> work(source, source + frames);
        sanitize_samples(work.data(), frames);
        convert_float_to_pcm(
            work.data(),
            work.data(),
            destination,
            frames,
            DspSnapshot{software_gain, false, 0.0F, soft_limiter},
            16000.0F,
            nullptr,
            *out_rms
        );
        return 0;
    } catch (...) {
        return -1;
    }
}

int32_t vm_audio_test_highpass(
    const float *source,
    uint32_t frames,
    float sample_rate,
    float cutoff_hz,
    float *destination
) {
    if (source == nullptr || destination == nullptr || frames == 0 ||
        frames > kMaximumBlockFrames || sample_rate < kMinimumSampleRate ||
        sample_rate > kMaximumSampleRate || cutoff_hz <= 0.0F) {
        return -1;
    }
    try {
        std::memcpy(destination, source, frames * sizeof(float));
        sanitize_samples(destination, frames);
        ButterworthHighpass4 filter(frames);
        filter.ensure_configured(static_cast<double>(sample_rate), static_cast<double>(cutoff_hz));
        filter.process_in_place(destination, frames);
        return 0;
    } catch (...) {
        return -1;
    }
}

int32_t vm_audio_test_noise_gate(
    const float *source,
    uint32_t frames,
    float sample_rate,
    float threshold_db,
    float *destination
) {
    if (source == nullptr || destination == nullptr || frames == 0 ||
        frames > kMaximumNativeBufferFrames || !std::isfinite(sample_rate) ||
        sample_rate < kMinimumSampleRate || sample_rate > kMaximumSampleRate) {
        return -1;
    }
    try {
        std::memcpy(destination, source, frames * sizeof(float));
        NoiseGateExpander gate;
        gate.process_in_place(
            destination,
            frames,
            sample_rate,
            NoiseGateSnapshot::sanitize_threshold_db(threshold_db)
        );
        return 0;
    } catch (...) {
        return -1;
    }
}

int32_t vm_audio_test_queue(
    uint32_t queue_blocks,
    uint32_t frames_per_block,
    uint32_t *out_read_blocks,
    uint64_t *out_dropped_blocks
) {
    if (queue_blocks < kMinimumQueueBlocks ||
        queue_blocks > kMaximumQueueBlocks || frames_per_block == 0 ||
        frames_per_block > kMaximumBlockFrames ||
        out_read_blocks == nullptr || out_dropped_blocks == nullptr) {
        return -1;
    }
    try {
        RawQueue queue(queue_blocks, frames_per_block);
        std::vector<float> source(frames_per_block, 0.25F);
        std::vector<float> destination(frames_per_block, 0.0F);
        for (uint32_t index = 0; index < queue_blocks; ++index) {
            if (!queue.push(source.data(), frames_per_block)) {
                return -1;
            }
        }
        // The full queue must reject rather than block its realtime producer.
        if (queue.push(source.data(), frames_per_block)) {
            return -1;
        }
        std::vector<float> oversized_source(frames_per_block + 1, 0.25F);
        if (queue.push(oversized_source.data(), frames_per_block + 1)) {
            return -1;
        }

        uint32_t read_blocks = 0;
        for (int index = 0; index < 2; ++index) {
            uint32_t frames = 0;
            if (queue.pop(destination.data(), frames_per_block, frames) !=
                    RawQueue::ReadState::Data ||
                frames != frames_per_block) {
                return -1;
            }
            ++read_blocks;
        }
        // These writes wrap to the two slots just released by the consumer.
        if (!queue.push(source.data(), frames_per_block) ||
            !queue.push(source.data(), frames_per_block)) {
            return -1;
        }
        queue.end();
        while (true) {
            uint32_t frames = 0;
            const auto state = queue.pop(
                destination.data(),
                frames_per_block,
                frames
            );
            if (state == RawQueue::ReadState::End) {
                break;
            }
            if (state != RawQueue::ReadState::Data ||
                frames != frames_per_block) {
                return -1;
            }
            ++read_blocks;
        }
        *out_read_blocks = read_blocks;
        *out_dropped_blocks = queue.dropped();

        // Exercise the semaphore-backed PCM queue as a long-running producer /
        // consumer pair. Every successful pop must consume its corresponding
        // wakeup, leaving an empty queue with no immediately available token.
        PCMQueue pcm_queue(queue_blocks, frames_per_block);
        std::vector<int16_t> pcm_source(frames_per_block, 1024);
        std::vector<int16_t> pcm_destination(frames_per_block, 0);
        for (uint32_t index = 0; index < 1024; ++index) {
            if (!pcm_queue.push(
                    pcm_source.data(),
                    frames_per_block,
                    0.25F
                )) {
                return -1;
            }
            uint32_t pcm_frames = 0;
            float pcm_rms = 0.0F;
            if (pcm_queue.pop(
                    pcm_destination.data(),
                    frames_per_block,
                    pcm_frames,
                    pcm_rms,
                    10
                ) != PCMQueue::ReadState::Data ||
                pcm_frames != frames_per_block) {
                return -1;
            }
        }
        if (pcm_queue.has_stale_wakeup_for_test()) {
            return -1;
        }
        uint32_t empty_frames = 0;
        float empty_rms = 0.0F;
        const auto empty_started = std::chrono::steady_clock::now();
        if (pcm_queue.pop(
                pcm_destination.data(),
                frames_per_block,
                empty_frames,
                empty_rms,
                5
            ) != PCMQueue::ReadState::Timeout) {
            return -1;
        }
        const auto empty_elapsed = std::chrono::steady_clock::now() - empty_started;
        if (empty_elapsed < std::chrono::milliseconds(1)) {
            return -1;
        }

        // An undersized destination is a caller error, not a timeout. The
        // rejected head must restore that token so a larger retry can read the
        // same block without data loss.
        PCMQueue undersized_queue(queue_blocks, frames_per_block);
        if (!undersized_queue.push(
                pcm_source.data(),
                frames_per_block,
                0.25F
            )) {
            return -1;
        }
        uint32_t required_frames = 0;
        float rejected_rms = 0.0F;
        if (undersized_queue.pop(
                pcm_destination.data(),
                frames_per_block - 1,
                required_frames,
                rejected_rms,
                10
            ) != PCMQueue::ReadState::DestinationTooSmall ||
            required_frames != frames_per_block) {
            return -1;
        }
        uint32_t following_frames = 0;
        float following_rms = 0.0F;
        if (undersized_queue.pop(
                pcm_destination.data(),
                frames_per_block,
                following_frames,
                following_rms,
                10
            ) != PCMQueue::ReadState::Data ||
            following_frames != frames_per_block ||
            std::abs(following_rms - 0.25F) > 1.0e-6F) {
            return -1;
        }

        // Exercise the same sequentially-consistent accepting/in-flight
        // handshake used by the AVAudioEngine tap. A callback may finish before
        // stop, or begin after stop and reject input; it may never accept input
        // after stop_accepting_tap_callbacks() returns.
        for (uint32_t iteration = 0; iteration < 512; ++iteration) {
            RawQueue tap_queue(4, 1);
            auto context = std::make_shared<RealtimeTapContext>(&tap_queue, 0);
            context->accepting.store(true, std::memory_order_seq_cst);
            std::atomic<bool> ready{false};
            std::atomic<bool> go{false};
            std::atomic<bool> stop_returned{false};
            std::atomic<bool> late_accept{false};
            std::thread callback([&]() {
                ready.store(true, std::memory_order_seq_cst);
                while (!go.load(std::memory_order_seq_cst)) {
                    std::this_thread::yield();
                }
                RealtimeTapCallbackScope callback_scope(context.get());
                if (callback_scope.accepting()) {
                    if (stop_returned.load(std::memory_order_seq_cst)) {
                        late_accept.store(true, std::memory_order_seq_cst);
                    }
                    const float sample = 0.25F;
                    context->queue->push(&sample, 1);
                }
            });
            while (!ready.load(std::memory_order_seq_cst)) {
                std::this_thread::yield();
            }
            go.store(true, std::memory_order_seq_cst);
            stop_accepting_tap_callbacks(context);
            stop_returned.store(true, std::memory_order_seq_cst);
            callback.join();
            if (late_accept.load(std::memory_order_seq_cst)) {
                return -1;
            }
        }
        return 0;
    } catch (...) {
        return -1;
    }
}

int32_t vm_audio_test_record_fault(
    vm_audio_stream *stream,
    int32_t fault_code
) {
    if (stream == nullptr ||
        fault_code < VM_AUDIO_RUNTIME_FAULT_CONVERTER_INPUT_UNAVAILABLE ||
        fault_code > VM_AUDIO_RUNTIME_FAULT_DISABLE_VOICE_PROCESSING_FAILED) {
        return -1;
    }
    record_runtime_fault(stream, fault_code);
    return 0;
}

int32_t vm_audio_test_exception_boundary(
    uint32_t exception_kind,
    char *error_buffer,
    size_t error_capacity
) {
    write_error(error_buffer, error_capacity, "");
    return run_abi_guarded(
        [&]() -> int32_t {
            if (exception_kind == 1) {
                throw std::runtime_error("test C++ exception");
            }
            if (exception_kind == 2) {
                [NSException raise:@"VocalMoreAudioTestException"
                            format:@"test Objective-C exception"];
            }
            write_error(error_buffer, error_capacity, "Invalid exception kind");
            return -1;
        },
        error_buffer,
        error_capacity
    );
}

}  // extern "C"
