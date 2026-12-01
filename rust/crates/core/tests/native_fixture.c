// SPDX-License-Identifier: GPL-3.0-only
// Device-free ABI fixture: assert single-thread ownership and inject slow calls.
#include "vocal_more_audio.h"
#include <pthread.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <unistd.h>
#include <time.h>

struct vm_audio_stream {
    pthread_t owner;
    int mode, stopped, prepared, blocks, saved_route, saved_channels;
    uint32_t frames;
    uint64_t runtime_faults;
    int32_t runtime_fault_code;
    vm_audio_wake *wake;
#ifdef VM_TEST_ROUTE_CHANGE
    int create_index, cold_start;
    uint32_t discontinuities;
#endif
#ifdef VM_TEST_WARM
    int draining, keep_warm, tail_read, end_read;
    uint64_t drained_frames;
#endif
};
static _Atomic int released = 0;
static _Atomic int entered = 0;
static _Atomic int creates = 0, destroys = 0, starts = 0, prepares = 0, reads = 0, route = 0;
static _Atomic int enumerations = 0, channel_changes = 0, legacy_stops = 0;
#if defined(VM_TEST_ROUTE_CHANGE) || defined(VM_TEST_TAP_AGE)
static _Atomic int burst_triggered = 0;
void vm_test_trigger_burst(void) { atomic_store(&burst_triggered, 1); }
#endif
int vm_test_legacy_stops(void) { return atomic_load(&legacy_stops); }
#if defined(VM_TEST_WARM) && !defined(VM_TEST_LEGACY_WARM)
static _Atomic int checked_aborts = 0, drain_timeouts = 0, warm_finishes = 0;
int vm_test_checked_aborts(void) { return atomic_load(&checked_aborts); }
int vm_test_drain_timeouts(void) { return atomic_load(&drain_timeouts); }
int vm_test_warm_finishes(void) { return atomic_load(&warm_finishes); }
#endif
void vm_test_release(void) { atomic_store(&released, 1); }
int vm_test_entered(void) { return atomic_load(&entered); }
int vm_test_creates(void) { return atomic_load(&creates); }
int vm_test_destroys(void) { return atomic_load(&destroys); }
int vm_test_starts(void) { return atomic_load(&starts); }
int vm_test_prepares(void) { return atomic_load(&prepares); }
int vm_test_reads(void) { return atomic_load(&reads); }
int vm_test_enumerations(void) { return atomic_load(&enumerations); }
void vm_test_switch_channels(void) { atomic_fetch_add(&channel_changes, 1); }
void vm_test_switch_route(void) { atomic_fetch_add(&route, 1); }
static void block_until_released(void) {
    atomic_store(&entered, 1);
    while (!atomic_load(&released)) usleep(1000);
}
static void check(vm_audio_stream *s) { if (!pthread_equal(s->owner, pthread_self())) abort(); }
uint32_t vm_audio_abi_version(void) { return 2; }
vm_audio_stream *vm_audio_create(int32_t rate, uint32_t frames, uint32_t queue,
    bool automatic, float gain, bool hp, float hz, bool limiter, char *error, size_t size) {
    if (rate != 16000 || frames != 640 || queue != 32) abort();
    vm_audio_stream *s = calloc(1, sizeof(*s));
    int create_index = 1 + atomic_fetch_add(&creates, 1);
#ifdef VM_TEST_ROUTE_CHANGE
    s->create_index = create_index;
#else
    (void)create_index;
#endif
    s->owner = pthread_self(); s->mode = (int)gain; s->frames = frames;
    return s;
}
vm_audio_stream *vm_audio_create_configured(int32_t rate, uint32_t frames, uint32_t queue,
    bool automatic, float gain, bool hp, float hz, bool limiter, bool voice,
    const char *device, uint32_t channels, char *error, size_t size) {
    if (frames != 1280 || voice || device == NULL || strcmp(device, "fixture mic") != 0 || channels != 3) abort();
    vm_audio_stream *s = vm_audio_create(rate, 640, queue, automatic, gain, hp, hz, limiter, error, size);
    s->frames = frames; return s;
}
int32_t vm_audio_list_devices(char *buffer, size_t capacity) {
    atomic_fetch_add(&enumerations, 1);
    char value[256];
    snprintf(value, sizeof(value), "[{\"name\":\"fixture mic\",\"uid\":\"route-%d\",\"index\":42,\"is_default\":true,\"max_input_channels\":3}]", atomic_load(&route));
    if (capacity <= strlen(value)) return -1;
    snprintf(buffer,capacity,"%s",value); return 0;
}
int32_t vm_audio_microphone_authorization(void) { return 3; }
#ifdef VM_TEST_MILESTONE3
static _Atomic int dsp_updates = 0, wake_returns = 0, broken_listener = 0;
int vm_test_dsp_updates(void) { return atomic_load(&dsp_updates); }
int vm_test_wake_returns(void) { return atomic_load(&wake_returns); }
void vm_test_break_listener(void) { atomic_store(&broken_listener, 1); }
uint64_t vm_audio_route_epoch(void) {
    return atomic_load(&broken_listener) ? 0 : 1 + (uint64_t)atomic_load(&route);
}
bool vm_audio_route_matches(vm_audio_stream *s) {
    check(s);
    return s->saved_route == atomic_load(&route) &&
           s->saved_channels == atomic_load(&channel_changes);
}

struct vm_audio_wake {
    pthread_mutex_t lock;
    pthread_cond_t ready;
    _Atomic int refs;
    int pending;
#ifdef VM_TEST_TAP_AGE
    pthread_t tap;
    _Atomic bool tap_running;
    _Atomic uint64_t last_tap_ns;
#endif
};

#ifdef VM_TEST_TAP_AGE
static _Atomic int tap_admissions = 0;
int vm_test_tap_admissions(void) { return atomic_load(&tap_admissions); }
static uint64_t monotonic_ns(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (uint64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}
static void *produce_tap(void *context) {
    vm_audio_wake *wake = context;
    while (atomic_load(&wake->tap_running)) {
        atomic_store(&wake->last_tap_ns, monotonic_ns());
        atomic_fetch_add(&tap_admissions, 1);
        usleep(20000);
    }
    return NULL;
}
static void stop_tap(vm_audio_wake *wake) {
    if (wake && atomic_exchange(&wake->tap_running, false)) pthread_join(wake->tap, NULL);
}
uint64_t vm_audio_wake_tap_age_ns(const vm_audio_wake *wake) {
    uint64_t last = atomic_load(&wake->last_tap_ns);
    return last == 0 ? UINT64_MAX : monotonic_ns() - last;
}
#endif

static vm_audio_wake *new_wake(void) {
    vm_audio_wake *wake = calloc(1, sizeof(*wake));
    pthread_mutex_init(&wake->lock, NULL);
    pthread_cond_init(&wake->ready, NULL);
    atomic_init(&wake->refs, 1);
#ifdef VM_TEST_TAP_AGE
    atomic_init(&wake->tap_running, true);
    atomic_init(&wake->last_tap_ns, 0);
    if (pthread_create(&wake->tap, NULL, produce_tap, wake) != 0) abort();
#endif
    return wake;
}

vm_audio_wake *vm_audio_wake_create(vm_audio_stream *s) {
    check(s);
    atomic_fetch_add(&s->wake->refs, 1);
    return s->wake;
}

void vm_audio_wake_signal(vm_audio_wake *wake) {
    pthread_mutex_lock(&wake->lock);
    wake->pending = 1;
    pthread_cond_signal(&wake->ready);
    pthread_mutex_unlock(&wake->lock);
}

void vm_audio_wake_destroy(vm_audio_wake *wake) {
    if (wake && atomic_fetch_sub(&wake->refs, 1) == 1) {
        pthread_cond_destroy(&wake->ready);
        pthread_mutex_destroy(&wake->lock);
        free(wake);
    }
}

void vm_audio_set_dsp(vm_audio_stream *s, float gain, bool hp, float hz, bool limiter) {
    check(s);
    atomic_fetch_add(&dsp_updates, 1);
}

void vm_audio_enable_pcm_rms(vm_audio_stream *s) { check(s); }

static void await_wake(vm_audio_wake *wake) {
    struct timespec deadline;
    timespec_get(&deadline, TIME_UTC);
    deadline.tv_sec++;
    pthread_mutex_lock(&wake->lock);
    while (!wake->pending &&
           pthread_cond_timedwait(&wake->ready, &wake->lock, &deadline) == 0) {}
    if (wake->pending) atomic_fetch_add(&wake_returns, 1);
    wake->pending = 0;
    pthread_mutex_unlock(&wake->lock);
}
#endif

int32_t vm_audio_start(vm_audio_stream *s, char *error, size_t size) {
    check(s); if (s->mode == 2) block_until_released();
#ifdef VM_TEST_WARM
    if (vm_audio_prepare(s, error, size) != 0) return -1;
#ifdef VM_TEST_ROUTE_CHANGE
    s->cold_start = 1;
    const int32_t result = vm_audio_resume(s, error, size);
    s->cold_start = 0;
    return result;
#else
    return vm_audio_resume(s, error, size);
#endif
#else
    atomic_fetch_add(&starts, 1); return 0;
#endif
}
#ifdef VM_TEST_WARM
int32_t vm_audio_prepare(vm_audio_stream *s, char *error, size_t size) {
    check(s); if (s->prepared) return 0;
    atomic_fetch_add(&prepares, 1);
    if (s->mode == 7) block_until_released();
    if (s->mode == 8) usleep(180000);
    s->saved_route = atomic_load(&route);
    s->saved_channels = atomic_load(&channel_changes);
    s->prepared = 1; return 0;
}
int32_t vm_audio_resume(vm_audio_stream *s, char *error, size_t size) {
    check(s); if (!s->prepared) abort();
#ifdef VM_TEST_ROUTE_CHANGE
    if (s->mode == 19 && !s->cold_start) {
        s->runtime_fault_code = VM_AUDIO_RUNTIME_FAULT_FORMAT_MISMATCH;
        s->runtime_faults++;
        return -1;
    }
    if (s->mode == 25 && !s->cold_start) {
        s->discontinuities = VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE;
        s->stopped = 1;
        return -1;
    }
#endif
#ifdef VM_TEST_MILESTONE3
#ifdef VM_TEST_TAP_AGE
    stop_tap(s->wake);
#endif
    vm_audio_wake_destroy(s->wake);
    s->wake = new_wake();
#endif
    atomic_fetch_add(&starts, 1);
    s->stopped = s->blocks = s->draining = s->tail_read = s->end_read = 0;
    s->drained_frames = 0;
    return 0;
}
int32_t vm_audio_pause(vm_audio_stream *s, char *error, size_t size) {
    return vm_audio_stop(s, error, size);
}
#endif

#if defined(VM_TEST_WARM) && !defined(VM_TEST_LEGACY_WARM)
int32_t vm_audio_begin_drain(vm_audio_stream *s, int32_t keep_warm) {
    check(s);
    if (s->draining || s->stopped) abort();
    s->draining = 1;
    s->keep_warm = keep_warm;
    return 0;
}

int32_t vm_audio_finish_drain(vm_audio_stream *s, int32_t keep_warm, uint32_t *flags) {
    check(s);
    const bool drained = s->draining && s->end_read && s->keep_warm == keep_warm;
    if (keep_warm && !drained) abort();
    if (s->mode == 3 && drained) block_until_released();
#ifdef VM_TEST_ROUTE_CHANGE
    if (s->mode == 27 && drained) block_until_released();
#endif
    if (!drained) atomic_fetch_add(&checked_aborts, 1);
    if (s->mode == 16 && !drained) {
        // ABI-2 drain versions predating checked abort refused before END.
        if (flags) *flags = 0;
        return -1;
    }
    const bool partial = s->mode == 6 || s->mode == 13 ||
                         (!keep_warm && s->mode == 17) ||
                         (keep_warm && (s->mode == 11 || s->mode == 12));
    if (flags) {
        *flags = partial ? VM_AUDIO_CLEANUP_ALL & ~VM_AUDIO_CLEANUP_ENGINE_STOPPED
                         : VM_AUDIO_CLEANUP_ALL;
    }
    if (partial && s->mode != 12) return -1;
    if (keep_warm) atomic_fetch_add(&warm_finishes, 1);
#ifdef VM_TEST_TAP_AGE
    stop_tap(s->wake);
#endif
    s->draining = 0;
    s->end_read = 0;
    s->stopped = 1;
    return 0;
}

#ifndef VM_TEST_NO_FRAME_STATS
int32_t vm_audio_frame_stats(const vm_audio_stream *s, vm_audio_frame_stats_t *out) {
    if (!pthread_equal(s->owner, pthread_self())) abort();
    if (!out) return -1;
    *out = (vm_audio_frame_stats_t){
        .accepted_frames = s->drained_frames,
        .drained_frames = s->drained_frames,
    };
#ifdef VM_TEST_ROUTE_CHANGE
    // Mode 25 admitted a block before resume failed. Mode 26 fills a
    // fixed native backlog once, before the owner starts reading it.
    if (s->mode == 25 && s->stopped) out->accepted_frames = 32 * s->frames + 333;
    if (s->mode == 26) out->accepted_frames = 128 * s->frames;
#endif
    return 0;
}
#endif
#endif
int32_t vm_audio_stop(vm_audio_stream *s, char *error, size_t size) {
    check(s);
    atomic_fetch_add(&legacy_stops, 1);
    if (s->mode == 6) return -1;
    if (s->mode == 3 && !s->stopped) block_until_released();
    if (s->mode == 15 || s->mode == 18) {
        s->runtime_fault_code = VM_AUDIO_RUNTIME_FAULT_ENGINE_STOP_FAILED;
        if (s->mode == 15) s->runtime_faults++;
    }
    s->stopped = 1;
    return 0;
}
int32_t vm_audio_read(vm_audio_stream *s, int16_t *dst, uint32_t capacity,
    uint32_t *frames, float *rms, uint32_t timeout, char *error, size_t size) {
    check(s);
#ifdef VM_TEST_ROUTE_CHANGE
    if (s->mode == 25 && s->stopped && s->drained_frames < 32 * capacity + 333) {
        *frames = s->drained_frames < 32 * capacity ? capacity : 333;
        *rms = 0.01f;
        for (uint32_t i = 0; i < *frames; ++i) dst[i] = 1000 + s->drained_frames + i;
        s->drained_frames += *frames;
        return VM_AUDIO_READ_DATA;
    }
#endif
    if (s->stopped) return 2;
    atomic_fetch_add(&reads, 1);
    if (capacity != s->frames) abort();
#ifdef VM_TEST_WARM
#ifndef VM_TEST_LEGACY_WARM
    if (s->draining && s->mode == 17 && !s->tail_read) {
        s->tail_read = 1;
        block_until_released();
        return VM_AUDIO_READ_TIMEOUT;
    }
    if (s->draining && s->mode == 14) {
        atomic_fetch_add(&drain_timeouts, 1);
        usleep(10000);
        return VM_AUDIO_READ_TIMEOUT;
    }
#endif
#ifdef VM_TEST_ROUTE_CHANGE
    if ((s->mode == 20 || s->mode == 24 || s->mode == 27) &&
        s->draining && s->tail_read < 2) {
        *frames = s->tail_read++ == 0 ? capacity : 321;
        *rms = 0.01f;
        for (uint32_t i = 0; i < *frames; ++i) dst[i] = 1000 * s->tail_read + i;
        s->drained_frames += *frames;
        return VM_AUDIO_READ_DATA;
    }
#endif
    if (s->draining && (s->mode != 1 || s->tail_read)) {
        s->end_read = 1;
        return VM_AUDIO_READ_END;
    }
    if (s->draining) {
        s->tail_read = 1;
        *frames = 321;
        *rms = 0.01f;
        for (uint32_t i = 0; i < *frames; ++i) dst[i] = 1000 + i;
        s->drained_frames += *frames;
        return VM_AUDIO_READ_DATA;
    }
    if (s->mode == 10 && s->blocks > 0) return VM_AUDIO_READ_ERROR;
#endif
#ifdef VM_TEST_ROUTE_CHANGE
    if ((s->mode == 20 || s->mode == 27) && s->blocks == 1) {
        if (s->mode == 20) block_until_released();
        s->runtime_fault_code = VM_AUDIO_RUNTIME_FAULT_CONFIG_CHANGE;
        s->runtime_faults++;
        s->discontinuities |= VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE;
        return VM_AUDIO_READ_TIMEOUT;
    }
    if (s->mode == 22 || s->mode == 24 || (s->mode == 21 && s->create_index == 1)) {
        s->discontinuities |= VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE;
        return VM_AUDIO_READ_TIMEOUT;
    }
    if (s->mode == 23) {
        if (s->blocks == 1) {
            while (!atomic_load(&burst_triggered)) usleep(1000);
        }
        if (s->blocks == 24) {
            block_until_released();
            return VM_AUDIO_READ_TIMEOUT;
        }
    }
    if (s->mode == 26) {
        usleep(40000);
        if (s->blocks >= 128) return VM_AUDIO_READ_TIMEOUT;
    }
#endif
#ifdef VM_TEST_MILESTONE3
    if (s->mode == 9 && s->blocks > 0) {
        await_wake(s->wake);
        return 0;
    }
#endif
#ifdef VM_TEST_TAP_AGE
    if (s->blocks == 1) {
        while (!atomic_load(&burst_triggered)) usleep(1000);
    }
    if (s->blocks >= 162) usleep(10000);
#else
    usleep(10000);
#endif
    if (s->mode == 5) return 0;
    *frames = capacity; *rms = 0.01f;
    for (uint32_t i = 0; i < capacity; ++i) dst[i] = 42 + (s->mode == 8 ? s->blocks : 0);
#ifdef VM_TEST_MILESTONE3
    // Distinguishable level verifies that the owner consumes the native RMS
    // only when the read stays intact. Split reads require local calculation.
    if (capacity > 640) {
        for (uint32_t i = 640; i < capacity; ++i) dst[i] = 4096;
    }
#endif
    s->blocks++;
#ifdef VM_TEST_WARM
    s->drained_frames += *frames;
#endif
    return 1;
}
void vm_audio_destroy(vm_audio_stream *s) {
    check(s);
    if (s->mode == 6) abort();
#ifdef VM_TEST_TAP_AGE
    stop_tap(s->wake);
#endif
#ifdef VM_TEST_MILESTONE3
    vm_audio_wake_destroy(s->wake);
#endif
    atomic_fetch_add(&destroys, 1);
    free(s);
}
uint64_t vm_audio_dropped_blocks(vm_audio_stream *s) { check(s); return 0; }
uint64_t vm_audio_runtime_fault_count(vm_audio_stream *s) {
    check(s);
    return s->runtime_faults;
}
#ifdef VM_TEST_ROUTE_CHANGE
uint32_t vm_audio_take_discontinuity(vm_audio_stream *s) {
    check(s);
    uint32_t result = s->discontinuities;
    s->discontinuities = 0;
    return result;
}
#endif
#ifndef VM_TEST_NO_FAULT_CODE
int32_t vm_audio_runtime_fault_code(vm_audio_stream *s) {
    check(s);
    return s->runtime_fault_code;
}
#endif

double vm_audio_source_sample_rate(vm_audio_stream *s) { check(s); return 48000; }
bool vm_audio_agc_enabled(vm_audio_stream *s) { check(s); return false; }
uint64_t vm_audio_first_tap_latency_ns(vm_audio_stream *s) { check(s); return 1000000; }
uint64_t vm_audio_first_pcm_latency_ns(vm_audio_stream *s) { check(s); return 2000000; }

static _Atomic int transliterations = 0;
int vm_test_transliterations(void) { return atomic_load(&transliterations); }
int32_t vm_platform_transliterate(const char *input, char *output, size_t capacity) {
    atomic_fetch_add(&transliterations, 1);
    // Fixture maps repeated UTF-8 CJK characters to ASCII syllables.
    const char *character = "\xe4\xb8\xad";
    size_t length = strlen(input);
    if (length >= capacity || length % 3 != 0) return -1;
    for (size_t i = 0; i < length; i += 3) {
        if (memcmp(input + i, character, 3) != 0) return -1;
        memcpy(output + i, "zho", 3);
    }
    output[length] = '\0';
    return 0;
}
