// SPDX-License-Identifier: GPL-3.0-only

#ifndef VOCAL_MORE_AUDIO_H
#define VOCAL_MORE_AUDIO_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#if defined(__GNUC__)
#define VM_AUDIO_EXPORT __attribute__((visibility("default")))
#else
#define VM_AUDIO_EXPORT
#endif

#ifdef __cplusplus
extern "C" {
#endif

typedef struct vm_audio_stream vm_audio_stream;
typedef struct vm_audio_stream vm_audio_stream_t;
typedef struct vm_audio_wake vm_audio_wake;

enum {
    VM_AUDIO_READ_ERROR = -1,
    VM_AUDIO_READ_TIMEOUT = 0,
    VM_AUDIO_READ_DATA = 1,
    VM_AUDIO_READ_END = 2,
};

enum {
    VM_AUDIO_RUNTIME_FAULT_NONE = 0,
    VM_AUDIO_RUNTIME_FAULT_CONVERTER_INPUT_UNAVAILABLE = 1,
    VM_AUDIO_RUNTIME_FAULT_CONVERTER_FAILED = 2,
    VM_AUDIO_RUNTIME_FAULT_REMOVE_TAP_FAILED = 3,
    VM_AUDIO_RUNTIME_FAULT_ENGINE_STOP_FAILED = 4,
    VM_AUDIO_RUNTIME_FAULT_DISABLE_VOICE_PROCESSING_FAILED = 5,
    VM_AUDIO_RUNTIME_FAULT_FORMAT_MISMATCH = 6,
    VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE = 7,
};

enum {
    VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE = 1u << 0,
    VM_AUDIO_DISCONTINUITY_FORMAT_MISMATCH = 1u << 1,
};

enum {
    VM_AUDIO_CLEANUP_CALLBACKS_SILENT = 1u << 0,
    VM_AUDIO_CLEANUP_TAP_REMOVED = 1u << 1,
    VM_AUDIO_CLEANUP_WORKER_EXITED = 1u << 2,
    VM_AUDIO_CLEANUP_ENGINE_STOPPED = 1u << 3,
    VM_AUDIO_CLEANUP_ALL = 0x0Fu,
};

typedef struct vm_audio_frame_stats {
    uint64_t accepted_frames;     // Source frames admitted to the raw ring.
    uint64_t drained_frames;      // Output frames returned by vm_audio_read.
    uint64_t discarded_frames;    // Converted frames dropped or abandoned.
    uint64_t rejected_tap_frames; // Rejected source frames whose length can be read safely.
} vm_audio_frame_stats_t;

VM_AUDIO_EXPORT uint32_t vm_audio_abi_version(void);

VM_AUDIO_EXPORT vm_audio_stream *vm_audio_create(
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
);

// Optional ABI 2 extensions. Old callers retain the original voice-processing
// behavior. Device names/UIDs are UTF-8; null/empty selects the system default.
VM_AUDIO_EXPORT vm_audio_stream *vm_audio_create_configured(
    int32_t target_sample_rate, uint32_t block_frames, uint32_t queue_blocks,
    bool automatic_gain, float software_gain, bool highpass_enabled,
    float highpass_frequency, bool soft_limiter, bool voice_processing,
    const char *input_device, uint32_t capture_channels,
    char *error_buffer, size_t error_capacity
);
// JSON array of {index,name,uid,is_default,max_input_channels,manufacturer,
// transport} plus optional input_volume and input_muted. A too-small
// destination returns -1; neither enumeration nor status requests permission.
VM_AUDIO_EXPORT int32_t vm_audio_list_devices(char *json_buffer, size_t capacity);
VM_AUDIO_EXPORT int32_t vm_audio_microphone_authorization(void);
// Read macOS Control Center preferred and active microphone modes without
// opening an audio stream or triggering microphone capture. Writes "standard",
// "wide_spectrum", "voice_isolation", or "unavailable" to each non-null buffer.
VM_AUDIO_EXPORT int32_t vm_audio_microphone_modes(
    char *preferred_buffer,
    size_t preferred_capacity,
    char *active_buffer,
    size_t active_capacity
);
// Zero means that route notifications are unavailable. The signature check
// compares the current default/selected device UID and input channels with the
// prepared graph. Call it on the stream owner.
VM_AUDIO_EXPORT uint64_t vm_audio_route_epoch(void);
VM_AUDIO_EXPORT bool vm_audio_route_matches(vm_audio_stream *stream);

// Create on the stream owner after start/resume. A token owns the current
// session's read notification and tap clock and can outlive the stream.
// Signal and tap-age reads may run on another thread while it owns the token.
// A wake returns VM_AUDIO_READ_TIMEOUT without discarding PCM.
VM_AUDIO_EXPORT vm_audio_wake *vm_audio_wake_create(vm_audio_stream *stream);
VM_AUDIO_EXPORT void vm_audio_wake_signal(vm_audio_wake *wake);
VM_AUDIO_EXPORT void vm_audio_wake_destroy(vm_audio_wake *wake);
// Monotonic time since the tap last admitted frames, or UINT64_MAX before admission.
VM_AUDIO_EXPORT uint64_t vm_audio_wake_tap_age_ns(const vm_audio_wake *wake);

// Opt into normalized RMS of the quantized PCM returned by vm_audio_read.
// Call on the stream owner before start. The original level is the default.
VM_AUDIO_EXPORT void vm_audio_enable_pcm_rms(vm_audio_stream *stream);

// Pure coherent downmix hook; planar channels, 1..3, no device access.
VM_AUDIO_EXPORT int32_t vm_audio_test_downmix(
    const float *const *channels, uint32_t channel_count,
    uint32_t frames, float *destination
);

// Configure VoiceProcessingIO without installing a tap or starting capture.
VM_AUDIO_EXPORT int32_t vm_audio_prepare(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
);

VM_AUDIO_EXPORT int32_t vm_audio_start(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
);

VM_AUDIO_EXPORT int32_t vm_audio_read(
    vm_audio_stream *stream,
    int16_t *destination,
    uint32_t destination_frames,
    uint32_t *out_frames,
    float *out_rms,
    uint32_t timeout_ms,
    char *error_buffer,
    size_t error_capacity
);

VM_AUDIO_EXPORT int32_t vm_audio_stop(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
);

// Ends the current PCM session but retains the initialized VoiceProcessingIO
// graph. vm_audio_resume() resets queues and installs fresh tap state for the next session.
VM_AUDIO_EXPORT int32_t vm_audio_pause(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
);

VM_AUDIO_EXPORT int32_t vm_audio_resume(
    vm_audio_stream *stream,
    char *error_buffer,
    size_t error_capacity
);

// Optional two-phase ABI 2 extensions. One owner thread serializes all stream
// calls and is the sole PCM reader. Legacy pause/stop callers retain their
// reader overlap contract.
// Opt in before start/resume to preserve PCM when the output ring fills.
// On a late start failure with admitted frames, read through END and finish
// cold. Startup failure has already closed input for that drain.
VM_AUDIO_EXPORT void vm_audio_enable_two_phase(vm_audio_stream *stream);
//
// Begin closes tap admission immediately. Any callback already admitted can
// finish its raw write before EOS. Begin never joins the converter. Read
// until VM_AUDIO_READ_END, including timeout wakes and short blocks, then
// finish with the same keep_warm value.
VM_AUDIO_EXPORT int32_t vm_audio_begin_drain(vm_audio_stream_t *stream, int32_t keep_warm);

// Reports independently completed cleanup phases, including on failure.
// ENGINE_STOPPED includes a successfully paused engine if keep_warm != 0.
// Resume is available only after successful warm cleanup with all bits set.
// With keep_warm == 0, finish can also abort a stream before begin or before
// END, discarding unread audio and performing checked terminal cleanup.
// After a cleanup failure, use stop/destroy to retry terminal cleanup.
VM_AUDIO_EXPORT int32_t vm_audio_finish_drain(
    vm_audio_stream_t *stream, int32_t keep_warm, uint32_t *cleanup_flags_out);

// Counters reset on session start/resume. Source and output frames can be
// measured at different sample rates.
VM_AUDIO_EXPORT int32_t vm_audio_frame_stats(
    const vm_audio_stream_t *stream, vm_audio_frame_stats_t *out);

// Consumes one owned handle. Passing nullptr is allowed, but passing the same
// non-null handle again after a successful destroy is undefined.
VM_AUDIO_EXPORT void vm_audio_destroy(vm_audio_stream *stream);

VM_AUDIO_EXPORT void vm_audio_set_dsp(
    vm_audio_stream *stream,
    float software_gain,
    bool highpass_enabled,
    float highpass_frequency,
    bool soft_limiter
);

VM_AUDIO_EXPORT void vm_audio_set_noise_gate(
    vm_audio_stream *stream,
    bool enabled,
    float threshold_db
);

VM_AUDIO_EXPORT double vm_audio_source_sample_rate(vm_audio_stream *stream);
VM_AUDIO_EXPORT bool vm_audio_agc_enabled(vm_audio_stream *stream);
VM_AUDIO_EXPORT uint64_t vm_audio_dropped_blocks(vm_audio_stream *stream);
VM_AUDIO_EXPORT uint64_t vm_audio_runtime_fault_count(vm_audio_stream *stream);
VM_AUDIO_EXPORT int32_t vm_audio_runtime_fault_code(vm_audio_stream *stream);
// Optional ABI 2 extension. Take and clear pending route discontinuities.
// Clearing the notification does not make a changed graph resumable.
VM_AUDIO_EXPORT uint32_t vm_audio_take_discontinuity(vm_audio_stream_t *stream);
// Monotonic durations relative to the current vm_audio_start() call. A zero
// value means the corresponding first-frame stage has not occurred yet.
VM_AUDIO_EXPORT uint64_t vm_audio_first_tap_latency_ns(vm_audio_stream *stream);
VM_AUDIO_EXPORT uint64_t vm_audio_first_pcm_latency_ns(vm_audio_stream *stream);

// Optional ABI 2 hot-standby extensions for low-latency HAL capture.
// Check whether the resolved input device (null/empty = system default) is
// eligible for idle hot standby without opening an audio stream.
// Returns 1 if eligible, 0 if bypassed (with reason written to reason_buffer),
// or -1 on error.
VM_AUDIO_EXPORT int32_t vm_audio_device_standby_eligible(
    const char *input_device,
    char *reason_buffer,
    size_t reason_capacity
);

// Start lightweight CoreAudio HAL standby into an in-memory rolling pre-roll
// ring buffer (preroll_ms clamped to 50..500 ms). No worker thread or PCM queue
// output runs during standby. Returns 0 when active, 1 when cleanly bypassed
// (e.g. Bluetooth/virtual device or voice processing), or -1 on hard error.
VM_AUDIO_EXPORT int32_t vm_audio_enter_standby(
    vm_audio_stream *stream,
    uint32_t preroll_ms,
    char *error_buffer,
    size_t error_capacity
);

// Promote an active standby stream to live capture on the next HAL callback
// boundary. When include_preroll is true, the frozen RAM prefix is spliced
// seamlessly ahead of the live callback. Returns 0 on success, -1 if standby
// was invalidated or unavailable (caller may fall back to cold start).
VM_AUDIO_EXPORT int32_t vm_audio_promote_standby(
    vm_audio_stream *stream,
    bool include_preroll,
    char *error_buffer,
    size_t error_capacity
);

// Physically stop and destroy a standby HAL IOProc, prove callbacks silent,
// remove device listeners, and wipe the RAM pre-roll buffer. Sets all four
// VM_AUDIO_CLEANUP_* bits on full verification. Returns 0 on verified release.
VM_AUDIO_EXPORT int32_t vm_audio_release_standby(
    vm_audio_stream *stream,
    uint32_t *cleanup_flags_out
);

// Returns true while a standby stream's route is valid and callbacks are alive.
VM_AUDIO_EXPORT bool vm_audio_standby_healthy(const vm_audio_stream *stream);

// Number of source-rate frames promoted from the pre-roll ring for the current
// or most recent session.
VM_AUDIO_EXPORT uint64_t vm_audio_preroll_frames(const vm_audio_stream *stream);

// Pure DSP smoke-test hook. It does not construct an engine or access a device.
VM_AUDIO_EXPORT int32_t vm_audio_test_process(
    const float *source,
    uint32_t frames,
    float software_gain,
    bool soft_limiter,
    int16_t *destination,
    float *out_rms
);

VM_AUDIO_EXPORT int32_t vm_audio_test_highpass(
    const float *source,
    uint32_t frames,
    float sample_rate,
    float cutoff_hz,
    float *destination
);

VM_AUDIO_EXPORT int32_t vm_audio_test_noise_gate(
    const float *source,
    uint32_t frames,
    float sample_rate,
    float threshold_db,
    float *destination
);

VM_AUDIO_EXPORT int32_t vm_audio_test_queue(
    uint32_t queue_blocks,
    uint32_t frames_per_block,
    uint32_t *out_read_blocks,
    uint64_t *out_dropped_blocks
);

VM_AUDIO_EXPORT int32_t vm_audio_test_record_fault(
    vm_audio_stream *stream,
    int32_t fault_code
);

VM_AUDIO_EXPORT int32_t vm_audio_test_exception_boundary(
    uint32_t exception_kind,
    char *error_buffer,
    size_t error_capacity
);

#ifdef __cplusplus
}
#endif

#endif
