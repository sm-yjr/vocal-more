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

namespace {
constexpr uint32_t output_frames =
    (wave2::additional_blocks + wave2::slots) * wave2::block_frames + wave2::tail_frames;
constexpr uint32_t source_frames = 3 * output_frames;
constexpr uint32_t raw_capacity = 2040;

AVAudioPCMBuffer *resampled_input(AVAudioFormat *format) {
    AVAudioPCMBuffer *input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:source_frames];
    assert(input);
    input.frameLength = source_frames;
    float *samples = input.floatChannelData[0];
    for (uint32_t i = 0; i < source_frames; ++i) {
        samples[i] = 0.05F * std::sin(2.0 * M_PI * 800.0 * i / 48000.0);
    }
    samples[0] = 0.0316227766F;
    samples[source_frames - 7] = -0.006F;
    return input;
}

AVAudioConverter *resampler(AVAudioFormat *source, AVAudioFormat *target) {
    AVAudioConverter *converter = [[AVAudioConverter alloc] initFromFormat:source toFormat:target];
    assert(converter);
    converter.sampleRateConverterQuality = AVAudioQualityHigh;
    return converter;
}

void start_resampled_capture(vm_audio_stream *stream) {
    AVAudioFormat *source = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:48000 channels:1];
    AVAudioFormat *target = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    AVAudioPCMBuffer *input = resampled_input(source);
    stream->raw_queue = std::make_unique<RawQueue>(raw_queue_budget(48000, raw_capacity, 1), 1);
    stream->converter = resampler(source, target);
    stream->converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:source frameCapacity:raw_capacity];
    stream->converter_output = [[AVAudioPCMBuffer alloc] initWithPCMFormat:target frameCapacity:4096];
    stream->source_sample_rate.store(48000);
    const auto started = monotonic_now_ns();
    stream->start_time_ns.store(started);
    stream->pcm_queue->reset(stream->two_phase);
    stream->tap_context = std::make_shared<RealtimeTapContext>(
        stream->raw_queue.get(), started, stream->pcm_queue->wake);
    stream->tap_context->accepting.store(true);
    AVAudioPCMBuffer *tap = [[AVAudioPCMBuffer alloc] initWithPCMFormat:source frameCapacity:raw_capacity];
    const TapBufferAccess access;
    for (uint32_t offset = 0; offset < source_frames;) {
        tap.frameLength = std::min(raw_capacity, source_frames - offset);
        std::copy_n(input.floatChannelData[0] + offset, tap.frameLength, tap.floatChannelData[0]);
        assert(enqueue_tap_input(*stream->tap_context, [&] { return access.read(tap); }));
        offset += tap.frameLength;
    }

    // Allow Core to receive the eight prefix blocks before the converter fills
    // all 32 slots. If capture is cancelled, terminal cleanup releases the gate.
    stream->observe_dsp_for_test = [stream, blocks = 0u](const DspSnapshot &) mutable {
        if (blocks++ != wave2::additional_blocks) return;
        while (!stream->pcm_queue->draining() && !stream->pcm_queue->aborted()) {
            std::this_thread::sleep_for(std::chrono::microseconds(100));
        }
    };
    stream->started.store(true);
    stream->worker = std::thread(worker_main, stream, raw_capacity);
}
}

// Compare the archived converter output against a separate converter given the
// entire source signal and EOS, bypassing the tap, worker, reader, and archive.
extern "C" int32_t vm_wave2_resampled_reference(int16_t *pcm, uint32_t frames) {
    @autoreleasepool {
        assert(frames == output_frames);
        AVAudioFormat *source = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:48000 channels:1];
        AVAudioFormat *target = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
        AVAudioPCMBuffer *input = resampled_input(source);
        AVAudioPCMBuffer *output = [[AVAudioPCMBuffer alloc] initWithPCMFormat:target frameCapacity:frames + 1];
        AVAudioConverter *converter = resampler(source, target);
        __block bool supplied = false;
        AVAudioConverterInputBlock provider = ^AVAudioBuffer *(AVAudioPacketCount, AVAudioConverterInputStatus *state) {
            if (!supplied) {
                supplied = true;
                *state = AVAudioConverterInputStatus_HaveData;
                return input;
            }
            *state = AVAudioConverterInputStatus_EndOfStream;
            return nil;
        };
        uint32_t offset = 0;
        for (;;) {
            output.frameLength = 0;
            NSError *error = nil;
            const auto status = [converter convertToBuffer:output error:&error withInputFromBlock:provider];
            assert(error == nil && output.frameLength <= frames - offset);
            for (uint32_t i = 0; i < output.frameLength;) {
                const auto count = std::min(wave2::block_frames, output.frameLength - i);
                float rms = 0;
                assert(vm_audio_test_process(output.floatChannelData[0] + i, count, 1, false,
                    pcm + offset, &rms) == 0);
                i += count;
                offset += count;
            }
            if (status == AVAudioConverterOutputStatus_EndOfStream) break;
            assert(status == AVAudioConverterOutputStatus_HaveData && output.frameLength != 0);
        }
        assert(offset == frames);
        return 0;
    }
}

// Substitute graph startup and control the scheduling of already admitted raw
// input. Rust still loads the real read, wake, stats, finish and destroy ABI.
extern "C" int32_t vm_audio_start(vm_audio_stream *stream, char *, size_t) {
    @autoreleasepool {
        assert(stream->block_frames == wave2::block_frames);
        if ([stream->input_device isEqualToString:@"resampled"]) {
            start_resampled_capture(stream);
            return 0;
        }
        wave2::queue_numbered_input(*stream, output_frames);
        wave2::prime_pcm_ring(*stream, wave2::additional_blocks);
        return 0;
    }
}

extern "C" uint64_t vm_audio_route_epoch() {
    return 1;
}

extern "C" int32_t vm_audio_begin_drain(vm_audio_stream *stream, int32_t keep_warm) {
    if (stream->converter != nil) {
        const int32_t result = vm_audio_device_begin_drain(stream, keep_warm);
        if (result == 0) {
            const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(250);
            while (!stream->pcm_queue->full_for_test() && std::chrono::steady_clock::now() < deadline) {
                std::this_thread::sleep_for(std::chrono::microseconds(100));
            }
            assert(stream->pcm_queue->full_for_test());
        }
        return result;
    }
    // The test triggers stop after Core has consumed the initial eight blocks.
    // Convert 32 admitted blocks before closing input, so the worker must wait
    // for a free PCM slot to publish the odd tail during the real drain.
    wave2::prime_pcm_ring(*stream, wave2::slots);
    const int32_t result = vm_audio_device_begin_drain(stream, keep_warm);
    if (result == 0) wave2::start_worker_and_wait_for_full_ring(*stream, wave2::block_frames);
    return result;
}
