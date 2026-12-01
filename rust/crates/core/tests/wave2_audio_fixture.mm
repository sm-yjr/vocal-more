// SPDX-License-Identifier: GPL-3.0-only
#include <functional>
#define VM_AUDIO_PIPELINE_PROBE
#define vm_audio_start vm_audio_device_start
#define vm_audio_begin_drain vm_audio_device_begin_drain
#define vm_audio_route_epoch vm_audio_device_route_epoch
#include "VocalMoreAudio.mm"
#undef vm_audio_start
#undef vm_audio_begin_drain
#undef vm_audio_route_epoch

#include "Wave2NumberedCapture.h"

// Substitute graph startup and control the scheduling of already admitted raw
// input. Rust still loads the real read, wake, stats, finish and destroy ABI.
extern "C" int32_t vm_audio_start(vm_audio_stream *stream, char *, size_t) {
    @autoreleasepool {
        assert(stream->block_frames == wave2::block_frames);
        wave2::queue_numbered_input(*stream,
            (wave2::additional_blocks + wave2::slots) * wave2::block_frames + wave2::tail_frames);
        wave2::prime_pcm_ring(*stream, wave2::additional_blocks);
        return 0;
    }
}

extern "C" uint64_t vm_audio_route_epoch() {
    return 1;
}

extern "C" int32_t vm_audio_begin_drain(vm_audio_stream *stream, int32_t keep_warm) {
    // The test triggers stop after Core has consumed the initial eight blocks.
    // Convert 32 admitted blocks before closing input, so the worker must wait
    // for a free PCM slot to publish the odd tail during the real drain.
    wave2::prime_pcm_ring(*stream, wave2::slots);
    const int32_t result = vm_audio_device_begin_drain(stream, keep_warm);
    if (result == 0) wave2::start_worker_and_wait_for_full_ring(*stream, wave2::block_frames);
    return result;
}
