// SPDX-License-Identifier: GPL-3.0-only
#pragma once

#include <cassert>

// Included by device-free probes after VocalMoreAudio.mm.
namespace wave2 {
constexpr uint32_t slots = 32;
constexpr uint32_t block_frames = 640;
constexpr uint32_t tail_frames = 333;
constexpr uint32_t additional_blocks = 8;

inline int16_t numbered_sample(uint32_t index) {
    return static_cast<int16_t>(static_cast<int32_t>(index) - 13000);
}

inline void queue_numbered_input(vm_audio_stream &stream, uint32_t frames) {
    stream.raw_queue = std::make_unique<RawQueue>(
        raw_queue_budget(16000, block_frames, 1), 1);
    AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    stream.converter_input = [[AVAudioPCMBuffer alloc]
        initWithPCMFormat:format frameCapacity:block_frames];
    AVAudioPCMBuffer *tap_buffer = [[AVAudioPCMBuffer alloc]
        initWithPCMFormat:format frameCapacity:block_frames];
    assert(stream.converter_input && tap_buffer);
    stream.source_sample_rate.store(16000);
    const auto start = monotonic_now_ns();
    stream.start_time_ns.store(start);
    stream.tap_context = std::make_shared<RealtimeTapContext>(stream.raw_queue.get(), start);
    stream.tap_context->accepting.store(true);

    const TapBufferAccess access;
    for (uint32_t offset = 0; offset < frames;) {
        const uint32_t count = std::min(block_frames, frames - offset);
        tap_buffer.frameLength = count;
        for (uint32_t i = 0; i < count; ++i) {
            const auto sample = numbered_sample(offset + i);
            // Stay clear of PCM16 truncation boundaries after float scaling.
            tap_buffer.floatChannelData[0][i] = (sample + (sample < 0 ? -0.25F : 0.25F)) / 32767.0F;
        }
        assert(enqueue_tap_input(*stream.tap_context, [&] { return access.read(tap_buffer); }));
        offset += count;
    }
    stream.started.store(true);
}

inline void prime_pcm_ring(vm_audio_stream &stream, uint32_t blocks) {
    float raw[block_frames];
    for (uint32_t block = 0; block < blocks; ++block) {
        uint32_t count = 0;
        assert(stream.raw_queue->pop(raw, block_frames, count) == RawQueue::ReadState::Data);
        assert(count == block_frames);
        consume_converted(&stream, raw, count);
    }
    assert(vm_audio_dropped_blocks(&stream) == 0);
}

inline void start_worker_and_wait_for_full_ring(vm_audio_stream &stream, uint32_t raw_capacity) {
    auto full = dispatch_semaphore_create(0);
    stream.pcm_queue->before_full_wait_for_test = [full] { dispatch_semaphore_signal(full); };
    stream.worker = std::thread(worker_main, &stream, raw_capacity);
    assert(dispatch_semaphore_wait(full, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) == 0);
}
} // namespace wave2
