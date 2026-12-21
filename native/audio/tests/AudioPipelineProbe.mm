// SPDX-License-Identifier: GPL-3.0-only
#include <functional>
#define VM_AUDIO_PIPELINE_PROBE
#include "../src/VocalMoreAudio.mm"
#include "Wave2NumberedCapture.h"

#include <array>
#include <cassert>
#include <cinttypes>
#include <cstdio>
#include <limits>

@interface ProbeInputNode : NSObject
@property(nonatomic) BOOL failRemoval;
@property(nonatomic) BOOL voiceProcessingDisabled;
@property(nonatomic, strong) AVAudioFormat *format;
@property(nonatomic, copy) AVAudioNodeTapBlock tap;
- (void)installTapOnBus:(AVAudioNodeBus)bus bufferSize:(AVAudioFrameCount)size
    format:(AVAudioFormat *)format block:(AVAudioNodeTapBlock)block;
- (BOOL)isVoiceProcessingEnabled;
- (void)removeTapOnBus:(AVAudioNodeBus)bus;
- (AVAudioFormat *)outputFormatForBus:(AVAudioNodeBus)bus;
@end

@implementation ProbeInputNode
- (void)installTapOnBus:(AVAudioNodeBus)bus bufferSize:(AVAudioFrameCount)size
    format:(AVAudioFormat *)format block:(AVAudioNodeTapBlock)block {
    assert(bus == 0 && size > 0 && format == self.format);
    self.tap = block;
}
- (BOOL)isVoiceProcessingEnabled { return !self.voiceProcessingDisabled; }
- (void)removeTapOnBus:(AVAudioNodeBus)bus {
    assert(bus == 0);
    if (self.failRemoval) {
        @throw [NSException exceptionWithName:@"ProbeTapRemoval" reason:nil userInfo:nil];
    }
    self.tap = nil;
}
- (AVAudioFormat *)outputFormatForBus:(AVAudioNodeBus)bus {
    assert(bus == 0);
    return self.format;
}
@end

@interface ProbeEngine : NSObject
@property(nonatomic) BOOL failStop;
@property(nonatomic, copy) void (^startHook)(void);
- (void)prepare;
- (BOOL)startAndReturnError:(NSError **)error;
- (void)pause;
- (void)stop;
- (BOOL)isRunning;
@end

@implementation ProbeEngine
- (void)prepare {}
- (void)pause {}
- (BOOL)startAndReturnError:(NSError **)error {
    (void)error;
    if (self.startHook) self.startHook();
    return YES;
}
- (void)stop {
    if (self.failStop) {
        @throw [NSException exceptionWithName:@"ProbeEngineStop" reason:nil userInfo:nil];
    }
}
- (BOOL)isRunning {
    return self.failStop;
}
@end

@interface ProbePCMBuffer : AVAudioPCMBuffer
@property(nonatomic) uint32_t lengthReads;
@end

@implementation ProbePCMBuffer
- (AVAudioFrameCount)frameLength {
    ++self.lengthReads;
    const AVAudioFrameCount frames = [super frameLength];
    return frames == 0 ? 0 : frames - 1;
}
@end

@interface ProbeAudioFormat : AVAudioFormat
@property(nonatomic) BOOL reportInterleaved;
@end

@implementation ProbeAudioFormat {
    AudioStreamBasicDescription _description;
}
- (const AudioStreamBasicDescription *)streamDescription {
    const auto *description = [super streamDescription];
    if (!self.reportInterleaved) return description;
    _description = *description;
    _description.mFormatFlags &= ~kAudioFormatFlagIsNonInterleaved;
    return &_description;
}
@end

namespace {

struct ReferenceDynamicsState {
    float envelope = 0.0F;
    float low_envelope = 0.0F;
    float lp_state = 0.0F;
};

float reference_band_gain(float env) {
    if (env <= 0.15848932F) return 1.0F;
    const float over_db = 20.0F * std::log10(env) + 14.0F;
    constexpr float slope = 1.0F / 2.5F - 1.0F;
    float gain_db = 0.0F;
    if (over_db >= 2.0F) {
        gain_db = slope * over_db;
    } else if (over_db > -2.0F) {
        const float delta = over_db + 2.0F;
        gain_db = slope * (delta * delta) / 8.0F;
    }
    return gain_db < 0.0F ? std::pow(10.0F, gain_db / 20.0F) : 1.0F;
}

float reference_dynamics(float sample, ReferenceDynamicsState &state, float rate) {
    const float lp_alpha = std::exp(-6.283185307179586F * 380.0F / rate);
    state.lp_state = lp_alpha * state.lp_state + (1.0F - lp_alpha) * sample;
    const float low = state.lp_state;
    const float high = sample - low;

    const float low_level = std::abs(low);
    const float low_coeff = std::exp(-1.0F / ((low_level > state.low_envelope ? 0.005F : 0.040F) * rate));
    state.low_envelope = low_coeff * state.low_envelope + (1.0F - low_coeff) * low_level;

    const float high_level = std::abs(high);
    const float high_coeff = std::exp(-1.0F / ((high_level > state.envelope ? 0.005F : 0.022F) * rate));
    state.envelope = high_coeff * state.envelope + (1.0F - high_coeff) * high_level;

    const float low_gain = reference_band_gain(state.low_envelope);
    const float high_gain = reference_band_gain(state.envelope);
    if (low_gain < 1.0F || high_gain < 1.0F) {
        sample = low * low_gain + high * high_gain;
    }

    constexpr float knee = 0.708F;
    constexpr float headroom = 0.944F - knee;
    if (std::abs(sample) > knee) {
        const float limited = knee + headroom * std::tanh((std::abs(sample) - knee) / headroom);
        sample = sample >= 0 ? limited : -limited;
    }
    return sample;
}

float legacy_broadband_dynamics(float sample, float &envelope, float rate) {
    const float level = std::abs(sample);
    const float coefficient = std::exp(-1.0F / ((level > envelope ? 0.005F : 0.090F) * rate));
    envelope = coefficient * envelope + (1.0F - coefficient) * level;
    if (envelope > 0.11220185F) {
        const float over_db = 20.0F * std::log10(envelope) + 16.0F;
        constexpr float slope = 1.0F / 3.0F - 1.0F;
        float gain_db = 0.0F;
        if (over_db >= 3.0F) {
            gain_db = slope * over_db;
        } else if (over_db > -3.0F) {
            const float delta = over_db + 3.0F;
            gain_db = slope * (delta * delta) / 12.0F;
        }
        if (gain_db < 0.0F) sample *= std::pow(10.0F, gain_db / 20.0F);
    }
    constexpr float knee = 0.708F;
    constexpr float headroom = 0.944F - knee;
    if (std::abs(sample) > knee) {
        const float limited = knee + headroom * std::tanh((std::abs(sample) - knee) / headroom);
        sample = sample >= 0 ? limited : -limited;
    }
    return sample;
}

void verify_dsp() {
    constexpr uint32_t sizes[] = {127, 389, 1, 1, 1, 233, 517, 3, 61, 141};
    constexpr double cutoffs[] = {50, 50, 310, 75, 75, 75, 500, 500, 55, 55};
    ButterworthHighpass4 filter(517);
    LowVoiceDynamics dynamics;
    BiquadSection first, second;
    ReferenceDynamicsState dyn_state;
    uint32_t offset = 0;
    for (size_t block = 0; block < std::size(sizes); ++block) {
        if (block == 7) {
            filter.reset();
            first.reset();
            second.reset();
            dynamics.reset();
            dyn_state = {};
        }
        const float rate = block < 6 ? 16000.0F : 48000.0F;
        const double cutoff = cutoffs[block];
        filter.ensure_configured(rate, cutoff);
        assert(filter.setup);
        first.configure_highpass(rate, cutoff, 0.541196100146197);
        second.configure_highpass(rate, cutoff, 1.3065629648763766);
        std::vector<float> whisper_and_plosive(sizes[block]);
        for (auto &sample : whisper_and_plosive) {
            const double whisper = 0.0007 * std::sin(offset * 0.42) + 0.002 * std::sin(offset * 0.02);
            const double loud = offset > 200 && offset < 650 ? 1.5 * std::sin(offset * 0.19) : 0;
            sample = static_cast<float>(whisper + loud + (offset % 179 == 0 ? -3.0 : 0.0));
            ++offset;
        }
        auto filtered = whisper_and_plosive;
        auto compressed = whisper_and_plosive;
        filter.process_in_place(filtered.data(), sizes[block]);
        dynamics.process_in_place(compressed.data(), sizes[block], rate);
        for (uint32_t i = 0; i < sizes[block]; ++i) {
            const float source = whisper_and_plosive[i];
            const float expected = static_cast<float>(second.process(first.process(source)));
            assert(std::abs(filtered[i] - expected) <= 2e-10F + 2e-7F * std::abs(expected));
            assert(std::abs(compressed[i] - reference_dynamics(source, dyn_state, rate)) <= 2e-7F);
        }
    }
}

void verify_dsp_snapshot_under_concurrent_updates() {
    constexpr uint32_t blocks = 64000;
    constexpr uint32_t block_frames = 8;
    vm_audio_stream stream(16000, block_frames, 4, false, 1.0F, false, 80.0F, false);
    uint32_t observed = 0;
    bool profile_b = false;
    auto first_block_loaded = dispatch_semaphore_create(0);
    auto writer_ready = dispatch_semaphore_create(0);
    auto start_updates = dispatch_semaphore_create(0);
    auto updates_active = dispatch_semaphore_create(0);
    stream.observe_dsp_for_test = [&](const DspSnapshot &dsp) {
        const bool profile_a = dsp.gain == 1.0F && !dsp.highpass_enabled &&
            dsp.highpass_frequency == 80.0F && !dsp.soft_limiter;
        profile_b = dsp.gain == 8.0F && dsp.highpass_enabled &&
            dsp.highpass_frequency == 320.0F && dsp.soft_limiter;
        assert(profile_a || profile_b);
        if (++observed == 1) {
            assert(profile_a);
            // Publish B after the first block loads A, before either DSP stage.
            dispatch_semaphore_signal(first_block_loaded);
            dispatch_semaphore_wait(writer_ready, DISPATCH_TIME_FOREVER);
        } else if (observed == 3) {
            // Require a writer update while the first stress block is in flight.
            dispatch_semaphore_signal(start_updates);
            dispatch_semaphore_wait(updates_active, DISPATCH_TIME_FOREVER);
        }
    };
    BiquadSection first, second;
    first.configure_highpass(16000, 320, ButterworthHighpass4::kQ1);
    second.configure_highpass(16000, 320, ButterworthHighpass4::kQ2);
    ReferenceDynamicsState dyn_state;
    const auto process_block = [&] {
        const float signal[block_frames] = {0.25F};
        consume_converted(&stream, signal, block_frames);
        int16_t pcm[block_frames];
        uint32_t frames = 0;
        float rms = 0.0F;
        assert(stream.pcm_queue->pop(pcm, block_frames, frames, rms, 0) == PCMQueue::ReadState::Data);
        assert(frames == block_frames);
        for (uint32_t i = 0; i < block_frames; ++i) {
            float sample = signal[i];
            if (profile_b) {
                sample = static_cast<float>(second.process(first.process(sample)));
                sample = reference_dynamics(sample * 8.0F, dyn_state, 16000.0F);
            }
            const auto expected = static_cast<int16_t>(sample * 32767.0F);
            assert(std::abs(pcm[i] - expected) <= 1);
        }
    };
    std::atomic<bool> reader_done{false};
    std::thread writer([&] {
        dispatch_semaphore_wait(first_block_loaded, DISPATCH_TIME_FOREVER);
        vm_audio_set_dsp(&stream, 8.0F, true, 320.0F, true);
        dispatch_semaphore_signal(writer_ready);
        dispatch_semaphore_wait(start_updates, DISPATCH_TIME_FOREVER);
        vm_audio_set_dsp(&stream, 1.0F, false, 80.0F, false);
        dispatch_semaphore_signal(updates_active);
        uint32_t updates = 1;
        do {
            vm_audio_set_dsp(&stream, 8.0F, true, 320.0F, true);
            vm_audio_set_dsp(&stream, 1.0F, false, 80.0F, false);
            updates += 2;
        } while (updates < blocks || !reader_done.load(std::memory_order_acquire));
    });
    process_block();
    assert(observed == 1 && !profile_b);
    process_block();
    assert(observed == 2 && profile_b);
    for (uint32_t i = 0; i < blocks; ++i) process_block();
    reader_done.store(true, std::memory_order_release);
    writer.join();
    assert(observed == blocks + 2 && stream.pcm_queue->dropped() == 0);
}

void verify_unity_gain_limiter() {
    constexpr float input[] = {0.05F, 0.95F, 1.2F, -1.2F, -0.95F, -0.05F};
    int16_t limited[std::size(input)];
    int16_t linear[std::size(input)];
    float limited_rms = 0.0F;
    float linear_rms = 0.0F;
    assert(vm_audio_test_process(input, std::size(input), 1.0F, true, limited, &limited_rms) == 0);
    assert(vm_audio_test_process(input, std::size(input), 1.0F, false, linear, &linear_rms) == 0);
    assert(linear[2] == 32767 && linear[3] == -32767);
    assert(limited[0] == linear[0] && limited[5] == linear[5]);
    assert(limited[1] < limited[2] && limited[1] < linear[1]);
    assert(limited[3] < limited[4] && limited[4] > linear[4]);
    assert(limited_rms == linear_rms);
    ReferenceDynamicsState dyn_state;
    for (size_t i = 0; i < std::size(input); ++i) {
        const auto expected = static_cast<int16_t>(32767.0F * reference_dynamics(input[i], dyn_state, 16000.0F));
        assert(std::abs(limited[i] - expected) <= 1);
        assert(std::abs(limited[i]) < 32767);
    }

    constexpr uint32_t block_frames = std::size(input);
    for (const float gain : {1.0F, 1.0000005F}) {
        vm_audio_stream stream(16000, block_frames, 4, false, gain, false, 0.0F, true);
        std::copy_n(input, block_frames, stream.pending.data());
        publish_pending(&stream, block_frames);
        int16_t pcm[block_frames];
        uint32_t frames = 0;
        float rms = 0.0F;
        assert(vm_audio_read(&stream, pcm, block_frames, &frames, &rms, 0, nullptr, 0) == VM_AUDIO_READ_DATA);
        assert(frames == block_frames && std::equal(pcm, pcm + frames, limited));
    }
}

void verify_nonfinite_limiter_input() {
    constexpr uint32_t block_frames = 3;
    constexpr float input[] = {
        0.25F, std::numeric_limits<float>::infinity(), std::numeric_limits<float>::quiet_NaN(),
        0.25F, -0.25F, 0.5F,
    };
    constexpr int16_t expected[] = {8191, 0, 0, 8191, -8191, 16383};
    vm_audio_stream stream(16000, block_frames, 4, false, 1.0F, false, 0.0F, true);
    for (uint32_t offset = 0; offset < std::size(input); offset += block_frames) {
        consume_converted(&stream, input + offset, block_frames);
        assert(std::isfinite(stream.dynamics.envelope));
        int16_t pcm[block_frames];
        uint32_t frames = 0;
        float rms = 0.0F;
        assert(vm_audio_read(&stream, pcm, block_frames, &frames, &rms, 0, nullptr, 0) == VM_AUDIO_READ_DATA);
        assert(frames == block_frames && std::equal(pcm, pcm + frames, expected + offset));
    }
}

void verify_worker_recovers_after_nonfinite_input() {
    constexpr uint32_t block_frames = wave2::block_frames;
    std::array<float, block_frames> tone;
    for (uint32_t i = 0; i < block_frames; ++i) {
        tone[i] = 0.35F * std::sin(2.0 * M_PI * 800.0 * i / 16000.0);
    }
    const auto capture = [&](float sample) {
        vm_audio_stream stream(16000, block_frames, 4, false, 4.0F, true, 173.0F, true);
        AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
        stream.converter_input = [[AVAudioPCMBuffer alloc]
            initWithPCMFormat:format frameCapacity:block_frames];
        stream.raw_queue = std::make_unique<RawQueue>(4, block_frames);
        auto first = tone;
        first[7] = sample;
        first[9] = std::isfinite(sample) ? 0.0F : std::numeric_limits<float>::infinity();
        assert(stream.raw_queue->push(first.data(), block_frames));
        assert(stream.raw_queue->push(tone.data(), block_frames));
        stream.raw_queue->end();
        worker_main(&stream, block_frames);
        std::array<int16_t, 2 * block_frames> pcm;
        for (uint32_t offset = 0; offset < pcm.size(); offset += block_frames) {
            uint32_t frames = 0;
            float rms = 0.0F;
            assert(vm_audio_read(&stream, pcm.data() + offset, block_frames, &frames, &rms, 0, nullptr, 0)
                == VM_AUDIO_READ_DATA);
            assert(frames == block_frames && std::isfinite(rms) && rms > 0.1F);
        }
        return pcm;
    };
    assert(capture(std::numeric_limits<float>::quiet_NaN()) == capture(0.0F));
    std::puts("worker high-pass and limiter recovered on the next clean block");
}

void verify_resampled_whisper_drain() {
    constexpr uint32_t block_frames = wave2::block_frames;
    constexpr uint32_t source_frames = 3 * (wave2::slots * block_frames + wave2::tail_frames);
    constexpr uint32_t raw_capacity = 2040;
    constexpr uint32_t callbacks = (source_frames + raw_capacity - 1) / raw_capacity;
    static_assert(callbacks == wave2::slots - 1);
    constexpr float rate = 16000.0F;
    constexpr float gain = 31.6227766F;
    const float cutoff = std::nextafter(173.0F, 174.0F);
    AVAudioFormat *source_format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:48000 channels:1];
    AVAudioFormat *target_format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:rate channels:1];
    assert(source_format && target_format);

    AVAudioPCMBuffer *input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:source_format frameCapacity:source_frames];
    assert(input);
    input.frameLength = source_frames;
    float *samples = input.floatChannelData[0];
    for (uint32_t i = 0; i < source_frames; ++i) {
        const float amplitude = i < 600 ? 0.0316227766F : (i < source_frames - 1500 ? 0.055F : 0.0018F);
        samples[i] = amplitude * std::sin(2.0 * M_PI * 800.0 * i / 48000.0);
    }
    samples[0] = 0.0316227766F; // -30 dBFS onset impulse.
    samples[1200] = 0.24F;      // Plosive during the voiced region.
    samples[source_frames - 7] = -0.006F; // Quiet impulse inside the converter's tail.

    // Convert the full input in one shot with EOS as the reference for the
    // worker's fragmented input and separate drain.
    AVAudioConverter *reference = [[AVAudioConverter alloc] initFromFormat:source_format toFormat:target_format];
    AVAudioPCMBuffer *resampled = [[AVAudioPCMBuffer alloc]
        initWithPCMFormat:target_format frameCapacity:source_frames / 3 + 1];
    assert(reference && resampled);
    reference.sampleRateConverterQuality = AVAudioQualityHigh;
    __block bool supplied = false;
    AVAudioConverterInputBlock provider = ^AVAudioBuffer *(
        AVAudioPacketCount, AVAudioConverterInputStatus *state
    ) {
        if (!supplied) {
            supplied = true;
            *state = AVAudioConverterInputStatus_HaveData;
            return input;
        }
        *state = AVAudioConverterInputStatus_EndOfStream;
        return nil;
    };
    std::vector<float> converted;
    for (;;) {
        resampled.frameLength = 0;
        NSError *error = nil;
        const auto status = [reference convertToBuffer:resampled error:&error withInputFromBlock:provider];
        assert(error == nil && converted.size() + resampled.frameLength <= source_frames / 3);
        const float *output = resampled.floatChannelData[0];
        converted.insert(converted.end(), output, output + resampled.frameLength);
        if (status == AVAudioConverterOutputStatus_EndOfStream) break;
        assert(status == AVAudioConverterOutputStatus_HaveData && resampled.frameLength > 0);
    }
    assert(converted.size() == source_frames / 3);

    vm_audio_stream stream(rate, block_frames, wave2::slots, false, gain, true, cutoff, true);
    stream.raw_queue = std::make_unique<RawQueue>(wave2::slots, raw_capacity);
    stream.converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:source_format frameCapacity:raw_capacity];
    stream.converter_output = [[AVAudioPCMBuffer alloc] initWithPCMFormat:target_format frameCapacity:4096];
    stream.converter = [[AVAudioConverter alloc] initFromFormat:source_format toFormat:target_format];
    assert(stream.converter && stream.converter_input && stream.converter_output);
    stream.converter.sampleRateConverterQuality = AVAudioQualityHigh;
    stream.source_sample_rate.store(48000);
    stream.observe_dsp_for_test = [&](const DspSnapshot &dsp) {
        assert(dsp.gain == gain && dsp.highpass_enabled && dsp.highpass_frequency == cutoff && dsp.soft_limiter);
    };
    for (uint32_t offset = 0; offset < source_frames;) {
        const uint32_t frames = std::min(raw_capacity, source_frames - offset);
        assert(stream.raw_queue->push(samples + offset, frames));
        offset += frames;
    }

    stream.started.store(true);
    assert(vm_audio_begin_drain(&stream, 1) == 0);
    wave2::start_worker_and_wait_for_full_ring(stream, raw_capacity);
    std::vector<int16_t> pcm;
    uint32_t last_frames = 0;
    bool control_wake_seen = false;
    for (;;) {
        int16_t block[block_frames];
        uint32_t frames = 0;
        float rms = 0.0F;
        const auto state = vm_audio_read(&stream, block, block_frames, &frames, &rms, 500, nullptr, 0);
        if (state == VM_AUDIO_READ_END) break;
        if (state == VM_AUDIO_READ_TIMEOUT) {
            // Begin-drain supplies one control wake before PCM.
            assert(!control_wake_seen && pcm.empty());
            control_wake_seen = true;
            continue;
        }
        assert(state == VM_AUDIO_READ_DATA && frames > 0);
        assert(last_frames == 0 || last_frames == block_frames);
        last_frames = frames;
        pcm.insert(pcm.end(), block, block + frames);
    }
    uint32_t flags = 0;
    assert(vm_audio_finish_drain(&stream, 1, &flags) == 0 && flags == VM_AUDIO_CLEANUP_ALL);
    assert(vm_audio_runtime_fault_count(&stream) == 0 && vm_audio_dropped_blocks(&stream) == 0);
    vm_audio_frame_stats_t stats{};
    assert(vm_audio_frame_stats(&stream, &stats) == 0);
    assert(stats.accepted_frames == source_frames && stats.drained_frames == pcm.size());
    assert(stats.discarded_frames == 0 && stats.rejected_tap_frames == 0);
    assert(pcm.size() == converted.size() && last_frames == pcm.size() % block_frames);

    BiquadSection first, second;
    first.configure_highpass(rate, cutoff, ButterworthHighpass4::kQ1);
    second.configure_highpass(rate, cutoff, ButterworthHighpass4::kQ2);
    ReferenceDynamicsState dyn_state;
    int max_error = 0;
    for (size_t i = 0; i < pcm.size(); ++i) {
        const float filtered = static_cast<float>(second.process(first.process(converted[i])));
        const float limited = reference_dynamics(filtered * gain, dyn_state, rate);
        const auto expected = static_cast<int16_t>(32767.0F * limited);
        max_error = std::max(max_error, std::abs(pcm[i] - expected));
        assert(std::abs(pcm[i]) < 32767);
    }
    assert(max_error <= 1);
    assert(std::abs(pcm.front()) > 1000 && std::abs(pcm.back()) > 100);
    std::printf("resampled: %u raw callbacks, %u input frames, %zu PCM16 samples, %u tail, "
        "onset=%d, end=%d, max reference error=%d LSB, cleanup=0x%x, discarded=0, dropped=0\n",
        callbacks, source_frames, pcm.size(), last_frames, pcm.front(), pcm.back(), max_error, flags);
}

void verify_numbered_full_ring_drain() {
    constexpr uint32_t frames = wave2::slots * wave2::block_frames + wave2::tail_frames;
    vm_audio_stream stream(16000, wave2::block_frames, wave2::slots, false, 1, false, 0, false);
    wave2::queue_numbered_input(stream, frames);
    wave2::prime_pcm_ring(stream, wave2::slots);
    assert(vm_audio_begin_drain(&stream, 1) == 0);
    wave2::start_worker_and_wait_for_full_ring(stream, wave2::block_frames);

    uint64_t digest = 0xcbf29ce484222325ULL;
    uint32_t offset = 0;
    bool control_wake_seen = false;
    for (;;) {
        int16_t block[wave2::block_frames];
        uint32_t count = 0;
        float rms = 0;
        const auto state = vm_audio_read(&stream, block, wave2::block_frames, &count, &rms, 500, nullptr, 0);
        if (state == VM_AUDIO_READ_END) break;
        if (state == VM_AUDIO_READ_TIMEOUT) {
            assert(!control_wake_seen && offset == 0);
            control_wake_seen = true;
            continue;
        }
        assert(state == VM_AUDIO_READ_DATA && offset < frames);
        assert(count == std::min(wave2::block_frames, frames - offset));
        for (uint32_t i = 0; i < count; ++i) {
            assert(block[i] == wave2::numbered_sample(offset + i));
            const auto sample = static_cast<uint16_t>(block[i]);
            digest = (digest ^ (sample & 0xff)) * 0x100000001b3ULL;
            digest = (digest ^ (sample >> 8)) * 0x100000001b3ULL;
        }
        offset += count;
    }
    uint32_t flags = 0;
    assert(vm_audio_finish_drain(&stream, 1, &flags) == 0 && flags == VM_AUDIO_CLEANUP_ALL);
    vm_audio_frame_stats_t stats{};
    assert(vm_audio_frame_stats(&stream, &stats) == 0);
    assert(offset == frames && stats.accepted_frames == frames && stats.drained_frames == frames);
    assert(stats.discarded_frames == 0 && stats.rejected_tap_frames == 0);
    assert(vm_audio_dropped_blocks(&stream) == 0 && vm_audio_runtime_fault_count(&stream) == 0);
    std::printf("native numbered: %u PCM16 samples, %u tail, FNV-1a-64=%016" PRIx64
        ", cleanup=0x%x, discarded=0, dropped=0\n", offset, wave2::tail_frames, digest, flags);
}

void verify_tap_validation() {
    constexpr uint32_t frames = 8;
    vm_audio_stream stream(16000, frames, 4, false, 1, false, 0, false);
    stream.raw_queue = std::make_unique<RawQueue>(RawQueueBudget{32, 4, frames}, 2);
    RealtimeTapContext tap(stream.raw_queue.get(), monotonic_now_ns());
    tap.accepting.store(true);
    const TapBufferAccess access;
    const auto make_buffer = [&](AVAudioCommonFormat type, uint32_t channels, BOOL interleaved) {
        AVAudioFormat *format = [[AVAudioFormat alloc] initWithCommonFormat:type
            sampleRate:16000 channels:channels interleaved:interleaved];
        assert(format != nil);
        AVAudioPCMBuffer *buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:frames];
        assert(buffer != nil);
        buffer.frameLength = frames;
        return buffer;
    };
    [[clang::objc_precise_lifetime]] AVAudioPCMBuffer *valid_buffer = make_buffer(AVAudioPCMFormatFloat32, 2, NO);
    const TapInput valid = access.read(valid_buffer);
    assert(valid.frames == frames && valid.format.mFormatID == kAudioFormatLinearPCM && valid.buffers != nullptr);
    struct {
        uint32_t count;
        AudioBuffer planes[2];
    } missing_channel{2, {valid.buffers->mBuffers[0], valid.buffers->mBuffers[1]}};
    static_assert(offsetof(decltype(missing_channel), planes) == offsetof(AudioBufferList, mBuffers));
    missing_channel.planes[1].mData = nullptr;

    uint64_t rejected_frames = 0;
    uint64_t dropped = 0;
    const auto reject = [&](const TapInput &input) {
        assert(!enqueue_tap_input(tap, [&] { return input; }));
        rejected_frames += input.frames;
        vm_audio_frame_stats_t stats{};
        assert(vm_audio_frame_stats(&stream, &stats) == 0);
        assert(stats.rejected_tap_frames == rejected_frames);
        assert(stats.accepted_frames == 0 && stats.discarded_frames == 0);
        assert(vm_audio_dropped_blocks(&stream) == ++dropped);
        uint32_t read_frames = 0;
        float destination[2][frames];
        float *planes[] = {destination[0], destination[1]};
        assert(stream.raw_queue->pop_channels(planes, frames, read_frames) == RawQueue::ReadState::Timeout);
        assert(tap.first_tap_latency_ns.load() == 0);
    };
    const auto reject_buffer = [&](AVAudioPCMBuffer *buffer) {
        [[clang::objc_precise_lifetime]] AVAudioPCMBuffer *owner = buffer;
        reject(access.read(owner));
    };
    reject_buffer(nil);
    reject_buffer(make_buffer(AVAudioPCMFormatFloat32, 2, YES));
    reject_buffer(make_buffer(AVAudioPCMFormatInt32, 2, NO));
    reject_buffer(make_buffer(AVAudioPCMFormatFloat32, 1, NO));
    reject({frames, valid.format, nullptr});
    reject({frames, valid.format, reinterpret_cast<const AudioBufferList *>(&missing_channel)});
    reject({0, valid.format, valid.buffers});

    // Hold the producer guard during a concurrent ingress. A rejected callback
    // must neither publish data nor release the first producer's guard.
    assert(!tap.tap_in_flight.exchange(true, std::memory_order_acquire));
    std::thread reentered([&] {
        assert(!enqueue_tap_input(tap, [&] {
            assert(false && "reentrant tap reached buffer access");
            return valid;
        }));
    });
    reentered.join();
    assert(tap.tap_in_flight.load());
    assert(vm_audio_dropped_blocks(&stream) == ++dropped);
    assert(stream.raw_queue->rejected.load() == rejected_frames);
    tap.tap_in_flight.store(false, std::memory_order_release);

    assert(enqueue_tap_input(tap, [&] { return valid; }));
    assert(tap.first_tap_latency_ns.load() > 0);
    assert(stream.raw_queue->accepted.load() == frames);
    assert(vm_audio_dropped_blocks(&stream) == dropped);
}

void verify_tap_rejects_uncached_classes() {
    constexpr uint32_t frames = 8;
    RawQueue ring(4, frames);
    RealtimeTapContext tap(&ring, monotonic_now_ns());
    tap.accepting.store(true);
    const TapBufferAccess access;
    ProbeAudioFormat *format = [[ProbeAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    ProbePCMBuffer *buffer = [[ProbePCMBuffer alloc] initWithPCMFormat:format frameCapacity:frames];
    assert(buffer != nil);
    buffer.frameLength = frames;
    buffer.lengthReads = 0;
    assert(!enqueue_tap_input(tap, [&] { return access.read(buffer); }));
    assert(buffer.lengthReads == 0);
    assert(ring.dropped() == 1 && ring.rejected.load() == 0);

    AVAudioPCMBuffer *known_buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:frames];
    assert(known_buffer.format == format);
    known_buffer.frameLength = frames;
    assert(!enqueue_tap_input(tap, [&] { return access.read(known_buffer); }));
    assert(ring.dropped() == 2 && ring.rejected.load() == frames);

    // Reenter from an accessor boundary using a known buffer. The losing
    // callback must return before any accessor is executed.
    AVAudioFormat *known_format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    known_buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:known_format frameCapacity:frames];
    known_buffer.frameLength = frames;
    assert(enqueue_tap_input(tap, [&] {
        assert(!enqueue_tap_input(tap, [&] {
            assert(false && "reentrant tap invoked a getter");
            return access.read(known_buffer);
        }));
        return access.read(known_buffer);
    }));
    assert(ring.dropped() == 3 && ring.accepted.load() == frames && ring.rejected.load() == frames);
    std::puts("tap guard rejected reentry before getters");
}

void verify_raw_ring_budget() {
    for (const uint32_t rate : {48000U, 96000U}) {
        for (const uint32_t configured_frames : {640U, 8192U}) {
            const uint32_t quantum = configured_frames * rate / 16000;
            for (uint32_t channels = 1; channels <= kMaximumDownmixChannels; ++channels) {
                const auto budget = raw_queue_budget(rate, quantum, channels);
                RawQueue ring(budget, channels);
                assert(ring.storage_bytes() <= 2 * 1024 * 1024);
                assert(budget.frames >= (channels == 4 && rate == 96000 ? 1.35 : 1.8) * rate);

                std::vector<float> plane(quantum);
                const float *planes[kMaximumDownmixChannels] = {
                    plane.data(), plane.data(), plane.data(), plane.data()};
                uint32_t remaining = budget.frames;
                while (remaining > 0) {
                    const uint32_t frames = std::min(remaining, quantum);
                    assert(ring.push_channels(planes, frames));
                    remaining -= frames;
                }
                assert(!ring.push_channels(planes, 1));
                assert(ring.accepted.load() == budget.frames && ring.rejected.load() == 1);
                assert(ring.dropped() == 1);
            }
        }
    }
}

void verify_raw_descriptor_exhaustion() {
    constexpr uint32_t rate = 96000;
    constexpr uint32_t quantum = 8192 * rate / 16000;
    constexpr uint32_t short_frames = 128;
    const auto budget = raw_queue_budget(rate, quantum, 1);
    RawQueue ring(budget, 1);
    assert(ring.storage_bytes() <= kRawRingByteBudget);
    assert(budget.blocks >= 1024);
    const uint32_t buffered_frames = budget.blocks * short_frames;
    assert(buffered_frames > 1.3 * rate && buffered_frames + short_frames <= budget.frames);

    float source[short_frames] = {0.25F};
    for (uint32_t i = 0; i < budget.blocks; ++i) {
        assert(ring.push(source, short_frames));
    }
    source[0] = -0.5F;
    assert(!ring.push(source, short_frames));
    assert(ring.accepted.load() == buffered_frames);
    assert(ring.dropped() == 1 && ring.rejected.load() == short_frames);

    uint32_t read_frames = 0;
    float destination[short_frames];
    assert(ring.pop(destination, short_frames, read_frames) == RawQueue::ReadState::Data);
    assert(read_frames == short_frames && destination[0] == 0.25F);
    assert(ring.push(source, short_frames));
    for (uint32_t i = 1; i < budget.blocks; ++i) {
        assert(ring.pop(destination, short_frames, read_frames) == RawQueue::ReadState::Data);
        assert(read_frames == short_frames && destination[0] == 0.25F);
    }
    assert(ring.pop(destination, short_frames, read_frames) == RawQueue::ReadState::Data);
    assert(read_frames == short_frames && destination[0] == -0.5F);
    assert(ring.pop(destination, short_frames, read_frames) == RawQueue::ReadState::Timeout);
}

void verify_worker_downmix() {
    constexpr uint32_t frames = 64;
    for (const uint32_t channels : {2U, 4U}) {
        vm_audio_stream stream(16000, frames, 4, false, 1, false, 0, false);
        stream.raw_queue = std::make_unique<RawQueue>(RawQueueBudget{frames * 2 + 3, 8, frames}, channels);
        AVAudioFormat *mono = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
        stream.converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:mono frameCapacity:frames];
        AVAudioChannelLayout *layout = [[AVAudioChannelLayout alloc] initWithLayoutTag:
            channels == 2 ? kAudioChannelLayoutTag_Stereo : kAudioChannelLayoutTag_Quadraphonic];
        AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channelLayout:layout];
        assert(format != nil);
        [[clang::objc_precise_lifetime]] AVAudioPCMBuffer *buffer =
            [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:frames];
        buffer.frameLength = frames;
        stream.source_sample_rate.store(16000);
        RealtimeTapContext tap(stream.raw_queue.get(), monotonic_now_ns());
        tap.accepting.store(true);
        const TapBufferAccess access;
        const TapInput input = access.read(buffer);
        float *const *samples = buffer.floatChannelData;

        // Advance both positions so the second test block straddles the end
        // of the frame ring. The worker must still downmix one callback at a time.
        for (uint32_t c = 0; c < channels; ++c) std::fill_n(samples[c], frames, 0.0F);
        assert(enqueue_tap_input(tap, [&] { return input; }));
        uint32_t read_frames = 0;
        assert(stream.raw_queue->pop_channels(samples, frames, read_frames) == RawQueue::ReadState::Data);
        assert(read_frames == frames);

        int16_t expected[2][frames] = {};
        for (uint32_t block = 0; block < 2; ++block) {
            for (uint32_t f = 0; f < frames; ++f) {
                const float waveform = (static_cast<int>(f % 8) - 3) / 16.0F;
                double sum = 0;
                for (uint32_t c = 0; c < channels; ++c) {
                    // All channels have correlation +1 or -1. The scalar
                    // reference aligns polarity to channel zero then averages.
                    const int sign = block == 1 && c % 2 == 1 ? -1 : 1;
                    samples[c][f] = sign * (waveform * (c + 1) / 8 + c / 128.0F);
                    sum += sign * samples[c][f];
                }
                expected[block][f] = static_cast<int16_t>(static_cast<float>(sum / channels) * 32767.0F);
            }
            assert(enqueue_tap_input(tap, [&] { return input; }));
        }
        stream.raw_queue->end();
        std::thread worker(worker_main, &stream, frames);
        worker.join();
        int16_t destination[frames];
        float rms = 0;
        for (const auto &block : expected) {
            assert(vm_audio_read(&stream, destination, frames, &read_frames, &rms, 0, nullptr, 0) ==
                VM_AUDIO_READ_DATA);
            assert(read_frames == frames && std::equal(std::begin(block), std::end(block), destination));
        }
        assert(vm_audio_read(&stream, destination, frames, &read_frames, &rms, 0, nullptr, 0) ==
            VM_AUDIO_READ_END);
        assert(vm_audio_dropped_blocks(&stream) == 0 && vm_audio_runtime_fault_count(&stream) == 0);
    }
}

void verify_same_rate_and_wake() {
    auto stream = std::make_unique<vm_audio_stream>(16000, 8, 4, false, 1, false, 0, false);
    stream->raw_queue = std::make_unique<RawQueue>(4, 8);
    AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    stream->converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:8];
    stream->source_sample_rate.store(16000.0);
    stream->start_time_ns.store(monotonic_now_ns());
    vm_audio_enable_pcm_rms(stream.get());
    auto wake = std::unique_ptr<vm_audio_wake, decltype(&vm_audio_wake_destroy)>(
        vm_audio_wake_create(stream.get()), vm_audio_wake_destroy);
    assert(wake);

    int16_t destination[8] = {};
    uint32_t frames = 0;
    float rms = 0.0F;
    const auto read = [&](uint32_t timeout) {
        return vm_audio_read(stream.get(), destination, 8, &frames, &rms, timeout, nullptr, 0);
    };
    std::thread controller([&] {
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
        vm_audio_wake_signal(wake.get());
    });
    const auto start = std::chrono::steady_clock::now();
    assert(read(1000) == VM_AUDIO_READ_TIMEOUT);
    assert(std::chrono::steady_clock::now() - start < std::chrono::milliseconds(800));
    controller.join();

    stream->pcm_queue->reset();
    vm_audio_wake_signal(wake.get());
    assert(!stream->pcm_queue->has_stale_wakeup_for_test());

    const float source[] = {-0.25F, 0.25F, -0.25F, 0.25F, -0.25F};
    AVAudioPCMBuffer *tap_buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:8];
    tap_buffer.frameLength = std::size(source);
    std::copy(std::begin(source), std::end(source), tap_buffer.floatChannelData[0]);
    const TapBufferAccess access;
    RealtimeTapContext tap(stream->raw_queue.get(), monotonic_now_ns());
    tap.accepting.store(true);
    assert(enqueue_tap_input(tap, [&] { return access.read(tap_buffer); }));
    assert(enqueue_tap_input(tap, [&] { return access.read(tap_buffer); }));
    stream->raw_queue->end();
    worker_main(stream.get(), 8);
    auto current = std::unique_ptr<vm_audio_wake, decltype(&vm_audio_wake_destroy)>(
        vm_audio_wake_create(stream.get()), vm_audio_wake_destroy);
    vm_audio_wake_signal(current.get());
    vm_audio_wake_signal(current.get());
    assert(read(0) == VM_AUDIO_READ_TIMEOUT);
    assert(read(0) == VM_AUDIO_READ_DATA && frames == 8);
    assert(destination[0] == -8191 && destination[5] == -8191 && destination[6] == 8191);
    assert(rms == 8191.0F / 32768.0F);
    assert(read(0) == VM_AUDIO_READ_DATA && frames == 2);
    assert(read(0) == VM_AUDIO_READ_END);
    vm_audio_frame_stats_t stats{};
    assert(vm_audio_frame_stats(stream.get(), &stats) == 0);
    assert(stats.accepted_frames == 10 && stats.drained_frames == 10);
    assert(stats.discarded_frames == 0 && stats.rejected_tap_frames == 0);
    assert(vm_audio_dropped_blocks(stream.get()) == 0);
    assert(vm_audio_runtime_fault_count(stream.get()) == 0);
    stream->raw_queue->reset();
    stream->pcm_queue->reset();
    assert(vm_audio_frame_stats(stream.get(), &stats) == 0);
    assert(stats.accepted_frames == 0 && stats.drained_frames == 0);
    stream.reset();
    vm_audio_wake_signal(wake.get());
    vm_audio_wake_signal(current.get());
}

void verify_partial_cleanup_preserves_status() {
    vm_audio_stream stream(16000, 8, 4, false, 1, false, 0, false);
    stream.voice_processing = false;
    auto *node = [ProbeInputNode new];
    node.failRemoval = YES;
    stream.input_node = (AVAudioInputNode *)node;
    stream.tap_needs_removal = true;
    stream.raw_queue = std::make_unique<RawQueue>(4, 8);
    stream.tap_context = std::make_shared<RealtimeTapContext>(stream.raw_queue.get(), 0);
    stream.tap_context->accepting.store(true);
    stream.started.store(true);
    {
        RealtimeTapCallbackScope admitted(stream.tap_context.get());
        assert(admitted.accepting());
        assert(vm_audio_begin_drain(&stream, 1) == 0);
        assert(!admitted.accepting());
        const float sample = 0.25F;
        assert(stream.raw_queue->push(&sample, 1));
    }
    uint32_t flags = VM_AUDIO_CLEANUP_ALL;
    assert(vm_audio_finish_drain(&stream, 1, &flags) != 0 && flags == 0);

    AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    stream.converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:8];
    stream.source_sample_rate.store(16000);
    stream.worker = std::thread(worker_main, &stream, 8);
    int16_t destination[8] = {};
    uint32_t frames = 0;
    float rms = 0;
    assert(vm_audio_read(&stream, destination, 8, &frames, &rms, 0, nullptr, 0) ==
        VM_AUDIO_READ_TIMEOUT); // Begin's control wake.
    assert(vm_audio_read(&stream, destination, 8, &frames, &rms, 500, nullptr, 0) ==
        VM_AUDIO_READ_DATA);
    assert(frames == 1 && destination[0] == 8191);
    assert(vm_audio_read(&stream, destination, 8, &frames, &rms, 500, nullptr, 0) ==
        VM_AUDIO_READ_END);

    assert(vm_audio_finish_drain(&stream, 1, &flags) != 0);
    assert(flags == (VM_AUDIO_CLEANUP_ALL & ~VM_AUDIO_CLEANUP_TAP_REMOVED));
    assert(vm_audio_runtime_fault_code(&stream) == VM_AUDIO_RUNTIME_FAULT_REMOVE_TAP_FAILED);
    assert(vm_audio_resume(&stream, nullptr, 0) != 0);
    node.failRemoval = NO;
    assert(vm_audio_stop(&stream, nullptr, 0) == 0);
    assert(vm_audio_runtime_fault_count(&stream) == 1);
}

void verify_running_converter_drain_transition() {
    constexpr uint32_t slots = 32;
    constexpr uint32_t block_frames = 640;
    vm_audio_stream stream(16000, block_frames, slots, false, 1, false, 0, false);
    stream.raw_queue = std::make_unique<RawQueue>(slots, block_frames);
    stream.tap_context = std::make_shared<RealtimeTapContext>(stream.raw_queue.get(), 0);
    stream.tap_context->accepting.store(true);
    AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    stream.converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:block_frames];
    stream.source_sample_rate.store(16000);
    const float block[block_frames] = {};
    for (uint32_t i = 0; i < slots; ++i) {
        consume_converted(&stream, block, block_frames);
    }
    assert(stream.raw_queue->push(block, block_frames));
    stream.started.store(true);
    auto publish_blocked = dispatch_semaphore_create(0);
    auto publish_continue = dispatch_semaphore_create(0);
    stream.pcm_queue->before_full_wait_for_test = [&] {
        dispatch_semaphore_signal(publish_blocked);
        dispatch_semaphore_wait(publish_continue, DISPATCH_TIME_FOREVER);
    };
    stream.pcm_queue->before_tap_close_for_test = [&] {
        // Admission must still be open on entry to the locked transition.
        assert(stream.tap_context->accepting.load());
        dispatch_semaphore_signal(publish_continue);
    };
    stream.worker = std::thread(worker_main, &stream, block_frames);
    dispatch_semaphore_wait(publish_blocked, DISPATCH_TIME_FOREVER);
    // The converter is already publishing into a full ring. Release it while
    // begin owns the space mutex so its drop decision races with the transition.
    assert(vm_audio_begin_drain(&stream, 1) == 0);
    assert(!stream.tap_context->accepting.load());
    int16_t pcm[block_frames] = {};
    uint32_t total_frames = 0;
    for (;;) {
        uint32_t frames = 0;
        float rms = 0.0F;
        const auto state = vm_audio_read(&stream, pcm, block_frames, &frames, &rms, 50, nullptr, 0);
        if (state == VM_AUDIO_READ_END) break;
        if (state == VM_AUDIO_READ_TIMEOUT) continue;
        assert(state == VM_AUDIO_READ_DATA && frames == block_frames);
        total_frames += frames;
    }
    uint32_t flags = 0;
    assert(vm_audio_finish_drain(&stream, 1, &flags) == 0 && flags == VM_AUDIO_CLEANUP_ALL);
    vm_audio_frame_stats_t stats{};
    assert(vm_audio_frame_stats(&stream, &stats) == 0);
    assert(total_frames == (slots + 1) * block_frames && stats.drained_frames == total_frames);
    assert(vm_audio_dropped_blocks(&stream) == 0 && stats.discarded_frames == 0);
}

void verify_checked_abort_and_legacy_stop() {
    for (const bool checked : {true, false}) {
        vm_audio_stream stream(16000, 8, 4, false, 1, false, 0, false);
        auto *engine = [ProbeEngine new];
        engine.failStop = YES;
        stream.engine = (AVAudioEngine *)engine;
        stream.raw_queue = std::make_unique<RawQueue>(4, 8);
        stream.tap_context = std::make_shared<RealtimeTapContext>(stream.raw_queue.get(), 0);
        stream.tap_context->accepting.store(true);
        stream.started.store(true);
        uint32_t flags = 0;
        if (!checked) assert(vm_audio_stop(&stream, nullptr, 0) == 0);
        assert(vm_audio_finish_drain(&stream, 0, &flags) != 0);
        assert(flags == (VM_AUDIO_CLEANUP_ALL & ~VM_AUDIO_CLEANUP_ENGINE_STOPPED));
        assert(vm_audio_runtime_fault_code(&stream) == VM_AUDIO_RUNTIME_FAULT_ENGINE_STOP_FAILED);
        if (checked) {
            assert(!stream.tap_context->accepting.load());
            engine.failStop = NO;
            assert(vm_audio_finish_drain(&stream, 0, &flags) == 0 && flags == VM_AUDIO_CLEANUP_ALL);
        }
    }
}

void verify_destroy_during_full_drain() {
    auto *stream = new vm_audio_stream(16000, 8, 4, false, 1, false, 0, false);
    stream->raw_queue = std::make_unique<RawQueue>(4, 8);
    AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    stream->converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:8];
    stream->source_sample_rate.store(16000);
    const float block[8] = {};
    for (int i = 0; i < 4; ++i) {
        consume_converted(stream, block, 8);
    }
    assert(stream->raw_queue->push(block, 3));
    stream->started.store(true);
    assert(vm_audio_begin_drain(stream, 0) == 0);
    stream->worker = std::thread(worker_main, stream, 8);
    std::this_thread::sleep_for(std::chrono::milliseconds(20));
    assert(vm_audio_dropped_blocks(stream) == 0);
    vm_audio_destroy(stream); // No reader is available to free a PCM slot.
}

void verify_configuration_change_drains_and_clears() {
    vm_audio_stream stream(16000, 8, 4, false, 1, false, 0, false);
    auto *engine = [ProbeEngine new];
    stream.engine = (AVAudioEngine *)engine;
    stream.raw_queue = std::make_unique<RawQueue>(4, 8);
    AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    stream.converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:8];
    stream.source_sample_rate.store(16000);
    stream.started.store(true);
    observe_configuration_changes(&stream);
    auto *center = [NSNotificationCenter defaultCenter];
    [center postNotificationName:AVAudioEngineConfigurationChangeNotification object:[ProbeEngine new]];
    assert(!stream.pcm_queue->wake->pending.load());
    assert(vm_audio_take_discontinuity(&stream) == 0);

    float block[8];
    std::fill(std::begin(block), std::end(block), 0.25F);
    for (int i = 0; i < 4; ++i) consume_converted(&stream, block, 8);
    assert(stream.raw_queue->push(block, 8));
    assert(stream.raw_queue->push(block, 3));
    auto full = dispatch_semaphore_create(0);
    auto resume = dispatch_semaphore_create(0);
    stream.pcm_queue->before_full_wait_for_test = [full, resume, blocked = false]() mutable {
        if (std::exchange(blocked, true)) return;
        dispatch_semaphore_signal(full);
        assert(dispatch_semaphore_wait(resume, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) == 0);
    };
    stream.worker = std::thread(worker_main, &stream, 8);
    assert(dispatch_semaphore_wait(full, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) == 0);
    [center postNotificationName:AVAudioEngineConfigurationChangeNotification object:engine];
    assert(stream.pcm_queue->wake->pending.load());
    assert(vm_audio_take_discontinuity(&stream) == VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE);
    assert(vm_audio_take_discontinuity(&stream) == 0);

    int16_t pcm[8] = {};
    uint32_t frames = 0;
    float rms = 0.0F;
    assert(vm_audio_read(&stream, pcm, 8, &frames, &rms, 0, nullptr, 0) == VM_AUDIO_READ_TIMEOUT);
    assert(!stream.pcm_queue->wake->pending.load());
    assert(stream.configuration->changed.load());

    dispatch_semaphore_signal(resume);
    uint32_t total = 0;
    for (;;) {
        const auto state = vm_audio_read(&stream, pcm, 8, &frames, &rms, 1000, nullptr, 0);
        if (state == VM_AUDIO_READ_END) break;
        assert(state == VM_AUDIO_READ_DATA);
        assert(std::all_of(pcm, pcm + frames, [](int16_t sample) { return sample == 8191; }));
        total += frames;
    }
    assert(total == 43 && vm_audio_dropped_blocks(&stream) == 0);
    assert(vm_audio_runtime_fault_count(&stream) == 1);
    assert(vm_audio_runtime_fault_code(&stream) == VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE);
    assert(vm_audio_stop(&stream, nullptr, 0) == 0);
    std::puts("legacy route change drained PCM and reported configuration fault");
    [center postNotificationName:AVAudioEngineConfigurationChangeNotification object:engine];
    assert(vm_audio_take_discontinuity(&stream) == 0);
    assert(vm_audio_take_discontinuity(nullptr) == 0);
}

void verify_prepare_device_change_settles_before_resume() {
    vm_audio_stream stream(16000, 8, 4, false, 1, false, 0, false);
    auto *engine = [ProbeEngine new];
    auto *input = [ProbeInputNode new];
    stream.engine = (AVAudioEngine *)engine;
    stream.input_node = (AVAudioInputNode *)input;
    stream.voice_processing = false;
    input.voiceProcessingDisabled = YES;
    input.format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:48000 channels:1];

    AudioDeviceID route_device = 106;
    assert(select_input_device(&stream, 106, route_device, [](AudioDeviceID) -> OSStatus {
        return kAudioUnitErr_InvalidProperty;
    }));
    assert(stream.selected_device == kAudioObjectUnknown && route_device == 106);

    auto *center = [NSNotificationCenter defaultCenter];
    stream.configuration->changed.store(true);
    stream.configuration->discontinuities.store(VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE);
    assert(select_input_device(&stream, 107, route_device, [&](AudioDeviceID selected) -> OSStatus {
        assert(selected == 107);
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_MSEC),
            dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
                input.format = [[AVAudioFormat alloc]
                    initStandardFormatWithSampleRate:16000 channels:1];
                [center postNotificationName:AVAudioEngineConfigurationChangeNotification object:engine];
            });
        return noErr;
    }));
    assert(stream.selected_device == 107 && route_device == 107);
    observe_configuration_changes(&stream);
    stream.prepared_tap_format = [input outputFormatForBus:0];
    assert(stream.prepared_tap_format.sampleRate == 16000);
    assert(vm_audio_take_discontinuity(&stream) == 0);

    stream.paused = true;
    stream.tap_channels = 1;
    stream.raw_capacity = stream.native_buffer_frames = 8;
    stream.raw_queue = std::make_unique<RawQueue>(4, 8);
    stream.tap_access.emplace();
    stream.converter_input = [[AVAudioPCMBuffer alloc]
        initWithPCMFormat:stream.prepared_tap_format frameCapacity:8];
    stream.source_sample_rate.store(stream.prepared_tap_format.sampleRate);
    assert(vm_audio_resume(&stream, nullptr, 0) == 0);
    assert(vm_audio_take_discontinuity(&stream) == 0);

    [center postNotificationName:AVAudioEngineConfigurationChangeNotification object:engine];
    assert(vm_audio_take_discontinuity(&stream) == VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE);
    assert(vm_audio_pause(&stream, nullptr, 0) == 0);
    assert(vm_audio_resume(&stream, nullptr, 0) != 0);
    assert(vm_audio_runtime_fault_code(&stream) == VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE);
    assert(vm_audio_stop(&stream, nullptr, 0) == 0);
    std::puts("prepare-time input change settled before resume; later change invalidated the graph");
}

void verify_warm_resume_fault_codes() {
    vm_audio_stream stream(16000, 8, 4, false, 1, false, 0, false);
    auto *engine = [ProbeEngine new];
    auto *input = [ProbeInputNode new];
    stream.engine = (AVAudioEngine *)engine;
    stream.input_node = (AVAudioInputNode *)input;
    stream.voice_processing = false;
    stream.paused = true;
    stream.tap_channels = 1;
    stream.raw_capacity = stream.native_buffer_frames = 8;
    stream.raw_queue = std::make_unique<RawQueue>(4, 8);
    stream.prepared_tap_format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    stream.tap_access.emplace();
    stream.converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:stream.prepared_tap_format frameCapacity:8];
    input.format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:48000 channels:1];
    assert(vm_audio_resume(&stream, nullptr, 0) == -1);
    assert(vm_audio_runtime_fault_code(&stream) == VM_AUDIO_RUNTIME_FAULT_FORMAT_MISMATCH);
    [[NSNotificationCenter defaultCenter]
        postNotificationName:AVAudioEngineConfigurationChangeNotification object:engine];
    assert(vm_audio_take_discontinuity(&stream) ==
        (VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE | VM_AUDIO_DISCONTINUITY_FORMAT_MISMATCH));
    assert(vm_audio_take_discontinuity(&stream) == 0);
    input.format = stream.prepared_tap_format;
    // A reused graph can carry counters from a previous session.
    const float previous_session[8] = {};
    assert(stream.raw_queue->push(previous_session, 8));
    assert(vm_audio_resume(&stream, nullptr, 0) == -1);
    assert(vm_audio_runtime_fault_code(&stream) == VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE);
    vm_audio_frame_stats_t stats{};
    assert(vm_audio_frame_stats(&stream, &stats) == 0);
    assert(stats.accepted_frames == 0 && stats.drained_frames == 0);
    assert(vm_audio_stop(&stream, nullptr, 0) == 0);
}

void verify_late_resume_failure_drains_full_ring() {
    constexpr auto block_frames = wave2::block_frames;
    constexpr auto total_frames = wave2::slots * block_frames + wave2::tail_frames;
    vm_audio_stream stream(16000, block_frames, wave2::slots, false, 1, false, 0, false);
    auto *engine = [ProbeEngine new];
    auto *input = [ProbeInputNode new];
    stream.engine = (AVAudioEngine *)engine;
    stream.input_node = (AVAudioInputNode *)input;
    stream.voice_processing = false;
    stream.paused = true;
    stream.tap_channels = 1;
    stream.raw_capacity = stream.native_buffer_frames = block_frames;
    stream.raw_queue = std::make_unique<RawQueue>(wave2::slots + 1, block_frames);
    stream.prepared_tap_format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
    stream.tap_access.emplace();
    stream.converter_input = [[AVAudioPCMBuffer alloc]
        initWithPCMFormat:stream.prepared_tap_format frameCapacity:block_frames];
    input.format = stream.prepared_tap_format;
    AVAudioPCMBuffer *buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:input.format frameCapacity:block_frames];
    AVAudioTime *time = [AVAudioTime timeWithSampleTime:0 atRate:16000];
    auto *pcm_queue = stream.pcm_queue.get();
    engine.startHook = ^{
        for (uint32_t offset = 0; offset < total_frames;) {
            buffer.frameLength = std::min(block_frames, total_frames - offset);
            for (uint32_t i = 0; i < buffer.frameLength; ++i) {
                const auto sample = wave2::numbered_sample(offset + i);
                buffer.floatChannelData[0][i] = (sample + (sample < 0 ? -0.25F : 0.25F)) / 32767.0F;
            }
            input.tap(buffer, time);
            offset += buffer.frameLength;
        }
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(1);
        while (!pcm_queue->full_for_test() && std::chrono::steady_clock::now() < deadline) {
            std::this_thread::sleep_for(std::chrono::milliseconds(1));
        }
        assert(pcm_queue->full_for_test());
    };
    vm_audio_enable_two_phase(&stream);
    char error[128]{};
    assert(vm_audio_resume(&stream, error, sizeof(error)) != 0);
    assert(std::strstr(error, "Running voice-processing state mismatch") != nullptr);
    assert(stream.drain_started && stream.pcm_queue->full_for_test());

    uint32_t offset = 0;
    for (;;) {
        int16_t pcm[block_frames];
        uint32_t frames = 0;
        float rms = 0.0F;
        const auto state = vm_audio_read(&stream, pcm, block_frames, &frames, &rms, 1000, nullptr, 0);
        if (state == VM_AUDIO_READ_END) break;
        if (state == VM_AUDIO_READ_TIMEOUT && offset == 0) continue;
        assert(state == VM_AUDIO_READ_DATA);
        assert(frames == std::min(block_frames, total_frames - offset));
        for (uint32_t i = 0; i < frames; ++i) assert(pcm[i] == wave2::numbered_sample(offset + i));
        offset += frames;
    }
    uint32_t flags = 0;
    assert(vm_audio_finish_drain(&stream, 0, &flags) == 0 && flags == VM_AUDIO_CLEANUP_ALL);
    vm_audio_frame_stats_t stats{};
    assert(vm_audio_frame_stats(&stream, &stats) == 0);
    assert(offset == total_frames && stats.accepted_frames == total_frames && stats.drained_frames == total_frames);
    assert(stats.discarded_frames == 0 && vm_audio_dropped_blocks(&stream) == 0);
    std::puts("late resume failure drained all 32 slots and the odd tail");
}

void verify_hal_standby_splice_and_wipe() {
    // 1. StandbyRing wraparound, freeze, chronological pop, and wipe.
    StandbyRing ring(10, 8, 1);
    float b1[4] = {1, 2, 3, 4};
    float b2[4] = {5, 6, 7, 8};
    float b3[4] = {9, 10, 11, 12}; // Evicts b1, keeps [5..12] (8 frames)
    const float *p1[1] = {b1};
    const float *p2[1] = {b2};
    const float *p3[1] = {b3};
    ring.push_planar(p1, 4);
    ring.push_planar(p2, 4);
    ring.push_planar(p3, 4);
    assert(ring.freeze(true) == 8);
    std::vector<float> got;
    float dst_buf[10] = {};
    float *dst[1] = {dst_buf};
    uint32_t popped = 0;
    while (ring.pop_frozen(dst, 10, popped)) {
        got.insert(got.end(), dst_buf, dst_buf + popped);
    }
    assert(got.size() == 8);
    for (size_t i = 0; i < got.size(); ++i) assert(got[i] == static_cast<float>(5 + i));
    ring.wipe();
    assert(ring.freeze(true) == 0);

    // 1b. Oversized callback retains newest suffix, and pop_frozen chunks smaller scratch.
    float small[3] = {100, 101, 102};
    float oversized[14];
    for (int i = 0; i < 14; ++i) oversized[i] = static_cast<float>(200 + i);
    const float *ps[1] = {small};
    const float *po[1] = {oversized};
    ring.push_planar(ps, 3);
    ring.push_planar(po, 14); // Keeps newest 10 frames: [204..213]
    assert(ring.freeze(true) == 10);
    std::vector<float> chunked;
    float tiny_dst[3] = {};
    float *tdst[1] = {tiny_dst};
    while (ring.pop_frozen(tdst, 3, popped)) {
        chunked.insert(chunked.end(), tiny_dst, tiny_dst + popped);
    }
    assert(chunked.size() == 10);
    for (size_t i = 0; i < chunked.size(); ++i) assert(chunked[i] == static_cast<float>(204 + i));
    ring.wipe();
    assert(ring.freeze(true) == 0);

    // 2. End-to-end single-producer HAL standby -> PromoteRequested -> Live splice.
    for (bool include_preroll : {true, false}) {
        constexpr uint32_t block_frames = 320;
        vm_audio_stream stream(16000, block_frames, 16, false, 1.0F, false, 0.0F, false);
        stream.voice_processing = false;
        stream.use_hal = true;
        stream.fast_first_pcm = true;
        stream.tap_channels = 1;
        stream.raw_capacity = 512;
        stream.raw_queue = std::make_unique<RawQueue>(16, 512);
        stream.standby_ring = std::make_unique<StandbyRing>(256, 16, 1);
        AVAudioFormat *fmt = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
        stream.converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:fmt frameCapacity:512];
        stream.source_sample_rate.store(16000.0);
        vm_audio_enable_two_phase(&stream);
        stream.pcm_queue->reset_keep_wake(true);

        stream.hal_context = std::make_shared<HalCaptureContext>(
            stream.raw_queue.get(),
            stream.standby_ring.get(),
            stream.pcm_queue->wake,
            stream.configuration,
            1,
            false,
            HalPhase::Idle
        );

        auto deliver = [&](uint32_t start_idx, uint32_t count) {
            std::vector<float> samples(count);
            for (uint32_t i = 0; i < count; ++i) {
                const auto sample = wave2::numbered_sample(start_idx + i);
                samples[i] = (sample + (sample < 0 ? -0.25F : 0.25F)) / 32767.0F;
            }
            AudioBufferList abl{};
            abl.mNumberBuffers = 1;
            abl.mBuffers[0].mNumberChannels = 1;
            abl.mBuffers[0].mDataByteSize = count * sizeof(float);
            abl.mBuffers[0].mData = samples.data();
            assert(hal_ioproc_callback(0, nullptr, &abl, nullptr, nullptr, nullptr, stream.hal_context.get()) == noErr);
        };

        // Feed 400 frames while Idle into a 256-frame ring -> retains [200..400) (200 frames).
        deliver(0, 100);
        deliver(100, 100);
        deliver(200, 100);
        deliver(300, 100);
        assert(stream.raw_queue->accepted.load() == 0);

        // Request promotion, start worker, deliver live frames [400..850).
        stream.hal_context->include_preroll.store(include_preroll, std::memory_order_release);
        stream.consume_preroll = true;
        stream.started.store(true, std::memory_order_release);
        stream.worker = std::thread(worker_main, &stream, stream.raw_capacity);
        stream.hal_context->phase.store(static_cast<uint32_t>(HalPhase::PromoteRequested), std::memory_order_seq_cst);

        deliver(400, 150);
        deliver(550, 150);
        deliver(700, 150);
        assert(vm_audio_begin_drain(&stream, 0) == 0);

        std::vector<int16_t> out_samples;
        int16_t pcm[block_frames];
        uint32_t frames = 0;
        float rms = 0.0F;
        for (;;) {
            const auto state = vm_audio_read(&stream, pcm, block_frames, &frames, &rms, 1000, nullptr, 0);
            if (state == VM_AUDIO_READ_END) break;
            if (state == VM_AUDIO_READ_TIMEOUT) continue;
            assert(state == VM_AUDIO_READ_DATA);
            out_samples.insert(out_samples.end(), pcm, pcm + frames);
        }
        uint32_t flags = 0;
        assert(vm_audio_finish_drain(&stream, 0, &flags) == 0 && flags == VM_AUDIO_CLEANUP_ALL);
        const uint32_t expected_start = include_preroll ? 200 : 400;
        const uint32_t expected_count = 850 - expected_start;
        assert(out_samples.size() == expected_count);
        for (uint32_t i = 0; i < expected_count; ++i) {
            assert(out_samples[i] == wave2::numbered_sample(expected_start + i));
        }
        vm_audio_frame_stats_t stats{};
        assert(vm_audio_frame_stats(&stream, &stats) == 0);
        assert(stats.accepted_frames == expected_count);
        assert(stats.drained_frames == expected_count);
        assert(stats.discarded_frames == 0 && vm_audio_dropped_blocks(&stream) == 0);
        assert(vm_audio_preroll_frames(&stream) == (include_preroll ? 200 : 0));
    }

    // 3. Close racing PromoteRequested before the next callback -> 0 frames, clean EOS.
    {
        vm_audio_stream stream(16000, 320, 8, false, 1.0F, false, 0.0F, false);
        stream.voice_processing = false;
        stream.use_hal = true;
        stream.tap_channels = 1;
        stream.raw_capacity = 512;
        stream.raw_queue = std::make_unique<RawQueue>(8, 512);
        stream.standby_ring = std::make_unique<StandbyRing>(256, 16, 1);
        AVAudioFormat *fmt = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
        stream.converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:fmt frameCapacity:512];
        stream.source_sample_rate.store(16000.0);
        vm_audio_enable_two_phase(&stream);
        stream.pcm_queue->reset_keep_wake(true);
        stream.hal_context = std::make_shared<HalCaptureContext>(
            stream.raw_queue.get(), stream.standby_ring.get(), stream.pcm_queue->wake,
            stream.configuration, 1, false, HalPhase::PromoteRequested);
        stream.hal_context->include_preroll.store(true);
        stream.consume_preroll = true;
        stream.started.store(true, std::memory_order_release);
        stream.worker = std::thread(worker_main, &stream, stream.raw_capacity);
        assert(vm_audio_begin_drain(&stream, 0) == 0);
        int16_t pcm[320];
        uint32_t frames = 0;
        float rms = 0.0F;
        for (;;) {
            const auto state = vm_audio_read(&stream, pcm, 320, &frames, &rms, 1000, nullptr, 0);
            if (state == VM_AUDIO_READ_END) break;
            assert(state == VM_AUDIO_READ_TIMEOUT);
        }
        uint32_t flags = 0;
        assert(vm_audio_finish_drain(&stream, 0, &flags) == 0 && flags == VM_AUDIO_CLEANUP_ALL);
        vm_audio_frame_stats_t stats{};
        assert(vm_audio_frame_stats(&stream, &stats) == 0);
        assert(stats.accepted_frames == 0 && stats.drained_frames == 0);
    }
    std::puts("HAL standby splice, preroll toggle, wipe, and pre-promotion cancel passed");
}

void verify_noise_gate_expander() {
    constexpr float rate = 16000.0F;
    constexpr float threshold_db = -38.0F;
    const auto rms_db = [](const std::vector<float> &samples, size_t begin, size_t end) {
        double sum_sq = 0.0;
        for (size_t i = begin; i < end; ++i) {
            assert(std::isfinite(samples[i]));
            sum_sq += static_cast<double>(samples[i]) * static_cast<double>(samples[i]);
        }
        const double rms = std::sqrt(sum_sq / static_cast<double>(end - begin));
        return static_cast<float>(rms > 1.0e-12 ? 20.0 * std::log10(rms) : -240.0);
    };
    const auto make_sine = [](uint32_t frames, float freq_hz, float target_rms_db) {
        std::vector<float> out(frames);
        const float peak = std::pow(10.0F, target_rms_db / 20.0F) * std::sqrt(2.0F);
        for (uint32_t i = 0; i < frames; ++i) {
            out[i] = peak * std::sin(2.0F * static_cast<float>(M_PI) * freq_hz * static_cast<float>(i) / rate);
        }
        return out;
    };

    {
        constexpr uint32_t frames = 8000;
        const auto noise = make_sine(frames, 1000.0F, -52.0F);
        std::vector<float> gated(frames, 0.0F);
        assert(vm_audio_test_noise_gate(noise.data(), frames, rate, threshold_db, gated.data()) == 0);
        const float in_db = rms_db(noise, 4000, frames);
        const float out_db = rms_db(gated, 4000, frames);
        const float attenuation_db = in_db - out_db;
        assert(attenuation_db >= 15.0F && attenuation_db <= 24.5F);
        bool has_nonzero = false;
        for (size_t i = 4000; i < frames; ++i) {
            if (std::abs(gated[i]) > 1.0e-6F) has_nonzero = true;
        }
        assert(has_nonzero);
    }

    {
        constexpr uint32_t frames = 4000;
        const auto speech = make_sine(frames, 500.0F, -18.0F);
        std::vector<float> gated(frames, 0.0F);
        assert(vm_audio_test_noise_gate(speech.data(), frames, rate, threshold_db, gated.data()) == 0);
        const float in_db = rms_db(speech, 320, frames);
        const float out_db = rms_db(gated, 320, frames);
        const float attenuation_db = in_db - out_db;
        assert(attenuation_db >= -0.05F && attenuation_db <= 0.5F);
    }

    {
        constexpr uint32_t speech_frames = 3200;
        constexpr uint32_t tail_frames = 16000;
        constexpr uint32_t total_frames = speech_frames + tail_frames;
        const auto speech = make_sine(speech_frames, 500.0F, -18.0F);
        const auto tail = make_sine(tail_frames, 1000.0F, -52.0F);
        std::vector<float> combined(total_frames);
        std::copy(speech.begin(), speech.end(), combined.begin());
        std::copy(tail.begin(), tail.end(), combined.begin() + speech_frames);

        std::vector<float> gated(total_frames, 0.0F);
        assert(vm_audio_test_noise_gate(combined.data(), total_frames, rate, threshold_db, gated.data()) == 0);

        const float early_in_db = rms_db(combined, speech_frames + 160, speech_frames + 2400);
        const float early_out_db = rms_db(gated, speech_frames + 160, speech_frames + 2400);
        assert(early_in_db - early_out_db <= 0.5F);

        const float late_in_db = rms_db(combined, speech_frames + 11200, total_frames);
        const float late_out_db = rms_db(gated, speech_frames + 11200, total_frames);
        const float late_atten_db = late_in_db - late_out_db;
        assert(late_atten_db >= 15.0F && late_atten_db <= 24.5F);
    }

    {
        float input[6] = {
            0.2F,
            std::numeric_limits<float>::quiet_NaN(),
            std::numeric_limits<float>::infinity(),
            -std::numeric_limits<float>::infinity(),
            0.2F,
            -0.2F,
        };
        float output[6] = {};
        assert(vm_audio_test_noise_gate(input, 6, rate, -38.0F, output) == 0);
        for (float s : output) assert(std::isfinite(s));
        assert(output[1] == 0.0F && output[2] == 0.0F && output[3] == 0.0F);

        const auto clamped_low = NoiseGateSnapshot::unpack(NoiseGateSnapshot{true, -120.0F}.pack());
        const auto clamped_high = NoiseGateSnapshot::unpack(NoiseGateSnapshot{true, 0.0F}.pack());
        const auto nan_fallback = NoiseGateSnapshot::unpack(
            NoiseGateSnapshot{false, std::numeric_limits<float>::quiet_NaN()}.pack()
        );
        assert(clamped_low.enabled && clamped_low.threshold_db == -65.0F);
        assert(clamped_high.enabled && clamped_high.threshold_db == -15.0F);
        assert(!nan_fallback.enabled && nan_fallback.threshold_db == -38.0F);
    }

    std::puts("noise gate expander attenuation, rapid open, hold tail, and clamping passed");
}

void verify_automatic_gain_dsp_bypass_invariant() {
    constexpr uint32_t block_frames = 320;
    constexpr float rate = 16000.0F;

    {
        vm_audio_stream stream(16000, block_frames, 4, true, 4.0F, false, 80.0F, true);
        stream.voice_processing = false;
        vm_audio_set_noise_gate(&stream, true, -38.0F);
        bool observed = false;
        stream.observe_dsp_for_test = [&](const DspSnapshot &dsp) {
            assert(dsp.gain == 4.0F && dsp.soft_limiter);
            observed = true;
        };

        const float quiet_peak = std::pow(10.0F, -64.0F / 20.0F) * std::sqrt(2.0F);
        for (uint32_t i = 0; i < block_frames; ++i) {
            stream.pending[i] = quiet_peak * std::sin(2.0F * static_cast<float>(M_PI) * 1000.0F * i / rate);
        }
        publish_pending(&stream, block_frames);
        assert(observed);
        int16_t pcm[block_frames];
        uint32_t frames = 0;
        float rms = 0.0F;
        assert(vm_audio_read(&stream, pcm, block_frames, &frames, &rms, 0, nullptr, 0) == VM_AUDIO_READ_DATA);
        assert(frames == block_frames);
        int16_t max_quiet_abs = 0;
        for (uint32_t i = 0; i < block_frames; ++i) {
            max_quiet_abs = std::max<int16_t>(max_quiet_abs, static_cast<int16_t>(std::abs(pcm[i])));
        }
        assert(max_quiet_abs < 25);

        for (uint32_t i = 0; i < block_frames; ++i) {
            stream.pending[i] = 0.05F * std::sin(2.0F * static_cast<float>(M_PI) * 500.0F * i / rate);
        }
        publish_pending(&stream, block_frames);
        assert(vm_audio_read(&stream, pcm, block_frames, &frames, &rms, 0, nullptr, 0) == VM_AUDIO_READ_DATA);
        assert(frames == block_frames);
        int16_t max_speech_abs = 0;
        for (uint32_t i = 160; i < block_frames; ++i) {
            max_speech_abs = std::max<int16_t>(max_speech_abs, static_cast<int16_t>(std::abs(pcm[i])));
        }
        assert(max_speech_abs > 5500);
    }

    {
        vm_audio_stream stream(16000, block_frames, 4, true, 4.0F, false, 80.0F, true);
        stream.voice_processing = true;
        vm_audio_set_noise_gate(&stream, true, -38.0F);
        bool observed = false;
        stream.observe_dsp_for_test = [&](const DspSnapshot &dsp) {
            assert(dsp.gain == 1.0F && !dsp.soft_limiter);
            observed = true;
        };

        std::fill_n(stream.pending.data(), block_frames, 0.002F);
        stream.pending[block_frames - 1] = 0.95F;
        publish_pending(&stream, block_frames);
        assert(observed);
        int16_t pcm[block_frames];
        uint32_t frames = 0;
        float rms = 0.0F;
        assert(vm_audio_read(&stream, pcm, block_frames, &frames, &rms, 0, nullptr, 0) == VM_AUDIO_READ_DATA);
        assert(frames == block_frames);
        assert(pcm[0] == static_cast<int16_t>(0.002F * 32767.0F));
        assert(pcm[block_frames - 1] == static_cast<int16_t>(0.95F * 32767.0F));
    }

    std::puts("automatic_gain DSP bypass invariant passed");
}

void verify_unvoiced_whisper_vowel_recovery() {
    constexpr float rate = 16000.0F;
    constexpr uint32_t burst_frames = 240;  // 15 ms plosive / sibilant burst
    constexpr uint32_t vowel_frames = 800;  // 50 ms quiet whispered vowel immediately following
    constexpr uint32_t total_frames = burst_frames + vowel_frames;

    const auto rms_slice = [](const std::vector<float> &buf, uint32_t begin, uint32_t end) {
        double sum = 0.0;
        for (uint32_t i = begin; i < end; ++i) {
            sum += static_cast<double>(buf[i]) * static_cast<double>(buf[i]);
        }
        return std::sqrt(sum / static_cast<double>(end - begin));
    };

    // 1. Low-frequency breath/plosive pop (120 Hz, 0.90 peak, 15 ms) -> quiet whispered vowel
    //    (multi-formant 1.1 kHz + 2.4 kHz @ -28 dBFS). Two-band crossover prevents sub-380 Hz
    //    pops from ducking the formant band.
    {
        std::vector<float> signal(total_frames, 0.0F);
        for (uint32_t i = 0; i < burst_frames; ++i) {
            signal[i] = 0.90F * std::sin(2.0F * static_cast<float>(M_PI) * 120.0F * i / rate);
        }
        for (uint32_t i = burst_frames; i < total_frames; ++i) {
            const float t = static_cast<float>(i - burst_frames) / rate;
            signal[i] = 0.032F * std::sin(2.0F * static_cast<float>(M_PI) * 1100.0F * t)
                      + 0.022F * std::sin(2.0F * static_cast<float>(M_PI) * 2400.0F * t);
        }

        std::vector<float> upgraded = signal;
        LowVoiceDynamics dynamics;
        dynamics.process_in_place(upgraded.data(), total_frames, rate);

        std::vector<float> legacy = signal;
        float legacy_env = 0.0F;
        for (float &s : legacy) s = legacy_broadband_dynamics(s, legacy_env, rate);

        const double dry_rms = rms_slice(signal, burst_frames + 80, total_frames);
        const double upgraded_rms = rms_slice(upgraded, burst_frames + 80, total_frames);
        const double legacy_rms = rms_slice(legacy, burst_frames + 80, total_frames);
        const double upgraded_loss_db = 20.0 * std::log10(upgraded_rms / dry_rms);
        const double legacy_loss_db = 20.0 * std::log10(legacy_rms / dry_rms);
        assert(upgraded_loss_db > -1.0);
        assert(upgraded_loss_db > legacy_loss_db + 3.0);
    }

    // 2. High-frequency sibilant/aspirated burst (3.5 kHz, 0.90 peak, 15 ms) -> quiet whispered
    //    vowel (50 ms). Fast high-band release (~22 ms) preserves far more post-burst vowel energy
    //    than legacy 90 ms broadband DRC.
    {
        std::vector<float> signal(total_frames, 0.0F);
        for (uint32_t i = 0; i < burst_frames; ++i) {
            signal[i] = 0.90F * std::sin(2.0F * static_cast<float>(M_PI) * 3500.0F * i / rate);
        }
        for (uint32_t i = burst_frames; i < total_frames; ++i) {
            const float t = static_cast<float>(i - burst_frames) / rate;
            signal[i] = 0.032F * std::sin(2.0F * static_cast<float>(M_PI) * 1200.0F * t)
                      + 0.022F * std::sin(2.0F * static_cast<float>(M_PI) * 2600.0F * t);
        }

        std::vector<float> upgraded = signal;
        LowVoiceDynamics dynamics;
        dynamics.process_in_place(upgraded.data(), total_frames, rate);

        std::vector<float> legacy = signal;
        float legacy_env = 0.0F;
        for (float &s : legacy) s = legacy_broadband_dynamics(s, legacy_env, rate);

        const double dry_rms = rms_slice(signal, burst_frames + 160, total_frames);
        const double upgraded_rms = rms_slice(upgraded, burst_frames + 160, total_frames);
        const double legacy_rms = rms_slice(legacy, burst_frames + 160, total_frames);
        const double upgraded_gain_over_legacy_db = 20.0 * std::log10(upgraded_rms / legacy_rms);
        assert(upgraded_rms > 0.85 * dry_rms);
        assert(upgraded_gain_over_legacy_db > 2.5);
    }

    // 3. Normal speech below -16 dBFS stays strictly linear; extreme peaks stay <= -0.4 dBFS.
    {
        constexpr uint32_t frames = 640;
        std::vector<float> linear(frames);
        for (uint32_t i = 0; i < frames; ++i) {
            linear[i] = 0.12F * std::sin(2.0F * static_cast<float>(M_PI) * 600.0F * i / rate);
        }
        auto processed = linear;
        LowVoiceDynamics dynamics;
        dynamics.process_in_place(processed.data(), frames, rate);
        for (uint32_t i = 0; i < frames; ++i) {
            assert(std::abs(processed[i] - linear[i]) <= 1e-6F);
        }

        std::vector<float> hot(frames, 2.0F);
        for (uint32_t i = 1; i < frames; i += 2) hot[i] = -2.0F;
        dynamics.process_in_place(hot.data(), frames, rate);
        for (float s : hot) {
            assert(std::isfinite(s));
            assert(std::abs(s) <= 0.955F);  // strictly <= -0.4 dBFS
        }
    }

    std::puts("unvoiced whisper vowel recovery and ceiling probe passed");
}

void verify_microphone_modes_abi() {
    char preferred[64] = {};
    char active[64] = {};
    assert(vm_audio_microphone_modes(preferred, sizeof(preferred), active, sizeof(active)) == 0);
    const auto valid_label = [](const char *label) {
        return std::strcmp(label, "standard") == 0
            || std::strcmp(label, "wide_spectrum") == 0
            || std::strcmp(label, "voice_isolation") == 0
            || std::strcmp(label, "unavailable") == 0;
    };
    assert(valid_label(preferred));
    assert(valid_label(active));
    assert(vm_audio_microphone_modes(preferred, 0, active, sizeof(active)) == -1);
    assert(vm_audio_microphone_modes(nullptr, 16, active, sizeof(active)) == -1);
    assert(vm_audio_microphone_modes(preferred, 4, active, sizeof(active)) == -1);
    std::printf("microphone modes ABI: preferred=%s active=%s\n", preferred, active);
}

}  // namespace

int main() {
    @autoreleasepool {
        verify_dsp();
        verify_dsp_snapshot_under_concurrent_updates();
        verify_unity_gain_limiter();
        verify_nonfinite_limiter_input();
        verify_worker_recovers_after_nonfinite_input();
        verify_resampled_whisper_drain();
        verify_numbered_full_ring_drain();
        verify_tap_validation();
        verify_tap_rejects_uncached_classes();
        verify_raw_ring_budget();
        verify_raw_descriptor_exhaustion();
        verify_worker_downmix();
        verify_same_rate_and_wake();
        verify_partial_cleanup_preserves_status();
        verify_running_converter_drain_transition();
        verify_checked_abort_and_legacy_stop();
        verify_destroy_during_full_drain();
        verify_configuration_change_drains_and_clears();
        verify_prepare_device_change_settles_before_resume();
        verify_warm_resume_fault_codes();
        verify_late_resume_failure_drains_full_ring();
        verify_hal_standby_splice_and_wipe();
        verify_noise_gate_expander();
        verify_automatic_gain_dsp_bypass_invariant();
        verify_unvoiced_whisper_vowel_recovery();
        verify_microphone_modes_abi();
    }
}
