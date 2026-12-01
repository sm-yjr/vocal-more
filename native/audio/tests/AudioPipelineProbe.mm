// SPDX-License-Identifier: GPL-3.0-only
#include <functional>
#define VM_AUDIO_PIPELINE_PROBE
#include "../src/VocalMoreAudio.mm"

#include <cassert>

@interface ProbeInputNode : NSObject
@property(nonatomic) BOOL failRemoval;
- (void)removeTapOnBus:(AVAudioNodeBus)bus;
@end

@implementation ProbeInputNode
- (void)removeTapOnBus:(AVAudioNodeBus)bus {
    assert(bus == 0);
    if (self.failRemoval) {
        @throw [NSException exceptionWithName:@"ProbeTapRemoval" reason:nil userInfo:nil];
    }
}
@end

@interface ProbeEngine : NSObject
@property(nonatomic) BOOL failStop;
- (void)stop;
- (BOOL)isRunning;
@end

@implementation ProbeEngine
- (void)stop {
    if (self.failStop) {
        @throw [NSException exceptionWithName:@"ProbeEngineStop" reason:nil userInfo:nil];
    }
}
- (BOOL)isRunning {
    return self.failStop;
}
@end

namespace {

float reference_dynamics(float sample, float &envelope, float rate) {
    const float level = std::abs(sample);
    const float coefficient = std::exp(-1.0F / ((level > envelope ? 0.005F : 0.090F) * rate));
    envelope = coefficient * envelope + (1.0F - coefficient) * level;
    if (envelope > 1.0e-5F) {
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
    float envelope = 0;
    uint32_t offset = 0;
    for (size_t block = 0; block < std::size(sizes); ++block) {
        if (block == 7) {
            filter.reset();
            first.reset();
            second.reset();
            dynamics.reset();
            envelope = 0;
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
            assert(std::abs(compressed[i] - reference_dynamics(source, envelope, rate)) <= 2e-7F);
        }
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
    assert(stream->raw_queue->push(source, 5));
    assert(stream->raw_queue->push(source, 5));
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

}  // namespace

int main() {
    @autoreleasepool {
        verify_dsp();
        verify_same_rate_and_wake();
        verify_partial_cleanup_preserves_status();
        verify_running_converter_drain_transition();
        verify_checked_abort_and_legacy_stop();
        verify_destroy_during_full_drain();
    }
}
