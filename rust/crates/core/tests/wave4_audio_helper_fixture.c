// SPDX-License-Identifier: GPL-3.0-only
#include "vocal_more_audio.h"
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/file.h>
#include <unistd.h>

// Four initial blocks, the 160-block Core FIFO, and eight IPC-buffered blocks.
#define BUFFERED_PAUSE_BLOCKS 172

struct vm_audio_wake {
    int pipe_fds[2];
    atomic_uint references;
};

struct vm_audio_stream {
    int graph_lock;
    uint32_t block;
    uint64_t frames;
    bool draining;
    bool discontinuity;
    vm_audio_wake *wake;
};

static char mode(void) {
    FILE *control = fopen(FIXTURE_DIR "/mode", "r");
    if (!control) return 'H';
    char selected = fgetc(control);
    fclose(control);
    return selected;
}

static void note(const char *path, char site) {
    FILE *log = fopen(path, "a");
    if (!log) abort();
    fprintf(log, "%c %d\n", site, getpid());
    fclose(log);
}

static void hang(char site) {
    note(FIXTURE_DIR "/hangs", site);
    for (;;) pause();
}

static void *join_target(void *unused) {
    hang('J');
    return NULL;
}

__attribute__((destructor)) static void cleanup_fixture(void) {
    if (mode() == 'V') hang('Z');
}

uint32_t vm_audio_abi_version(void) {
    if (mode() == 'I') hang('I');
    return 2;
}
#ifndef WITHOUT_AUTH
int32_t vm_audio_microphone_authorization(void) { return 3; }
#endif
uint64_t vm_audio_route_epoch(void) { return 1; }
bool vm_audio_route_matches(vm_audio_stream *s) { return true; }

int32_t vm_audio_list_devices(char *out, size_t capacity) {
    if (mode() == 'L') hang('L');
    return snprintf(out, capacity, "[{\"name\":\"Wave 4 fixture\"}]") < capacity ? 0 : -1;
}

int32_t vm_platform_transliterate(const char *text, char *out, size_t capacity) {
    return snprintf(out, capacity, "fixture transliteration") < capacity ? 0 : -1;
}

vm_audio_stream *vm_audio_create(
    int32_t rate, uint32_t block_frames, uint32_t capacity, bool agc,
    float gain, bool hpf, float hz, bool limiter, char *error, size_t error_capacity
) {
    int fd = open(FIXTURE_DIR "/live-graph", O_CREAT | O_RDWR, 0600);
    if (fd < 0) abort();
    // fs2::FileExt::try_lock_exclusive uses the same nonblocking flock on Unix.
    if (flock(fd, LOCK_EX | LOCK_NB) != 0) {
        note(FIXTURE_DIR "/overlap", 'X');
        close(fd);
        return NULL;
    }
    vm_audio_stream *s = calloc(1, sizeof(*s));
    s->graph_lock = fd;
    s->wake = calloc(1, sizeof(*s->wake));
    if (pipe(s->wake->pipe_fds) != 0) abort();
    for (int i = 0; i < 2; ++i) {
        if (fcntl(s->wake->pipe_fds[i], F_SETFL, O_NONBLOCK) != 0) abort();
    }
    atomic_init(&s->wake->references, 1);
    return s;
}

vm_audio_wake *vm_audio_wake_create(vm_audio_stream *s) {
    atomic_fetch_add(&s->wake->references, 1);
    return s->wake;
}

void vm_audio_wake_signal(vm_audio_wake *wake) {
    if (mode() == 'W') note(FIXTURE_DIR "/wakes", 'W');
    char byte = 0;
    (void)write(wake->pipe_fds[1], &byte, 1);
}

void vm_audio_wake_destroy(vm_audio_wake *wake) {
    if (atomic_fetch_sub(&wake->references, 1) == 1) {
        close(wake->pipe_fds[0]);
        close(wake->pipe_fds[1]);
        free(wake);
    }
}

int32_t vm_audio_prepare(vm_audio_stream *s, char *error, size_t capacity) {
    const char selected = mode();
    if (selected == 'P' || selected == 'V') hang(selected);
    return 0;
}

int32_t vm_audio_start(vm_audio_stream *s, char *error, size_t capacity) {
    s->block = 0;
    s->frames = 0;
    s->draining = false;
    s->discontinuity = false;
    if (mode() == 'S') hang('S');
    if (mode() == 'E') _exit(67);
    return 0;
}

int32_t vm_audio_resume(vm_audio_stream *s, char *error, size_t capacity) {
    return vm_audio_start(s, error, capacity);
}

void vm_audio_enable_two_phase(vm_audio_stream *s) {}
void vm_audio_enable_pcm_rms(vm_audio_stream *s) {}

int32_t vm_audio_read(
    vm_audio_stream *s, int16_t *samples, uint32_t capacity, uint32_t *count,
    float *rms, uint32_t wait_ms, char *error, size_t error_capacity
) {
    const char selected = mode();
    if (selected == 'B' && s->block == 4) {
        while (access(FIXTURE_DIR "/release-burst", F_OK) != 0) usleep(1000);
    }
    if (selected != 'B' && s->block >= 4 && !s->draining) {
        bool wake_test = selected == 'W';
        if (wake_test) note(FIXTURE_DIR "/reading", 'W');
        struct pollfd fd = {s->wake->pipe_fds[0], POLLIN, 0};
        if (poll(&fd, 1, wake_test ? 3000 : (int)wait_ms) > 0) {
            char bytes[64];
            while (read(fd.fd, bytes, sizeof(bytes)) > 0) {}
        }
        return VM_AUDIO_READ_TIMEOUT;
    }
    if (s->block >= (selected == 'B' ? BUFFERED_PAUSE_BLOCKS : 5)) return VM_AUDIO_READ_END;
    *count = selected == 'B' || s->block < 4 ? 640 : 123;
    if (capacity < *count) return VM_AUDIO_READ_ERROR;
    const uint32_t marker = (uint32_t)getpid();
    for (uint32_t i = 0; i < *count; ++i) {
        switch (i) {
            case 0: samples[i] = (int16_t)marker; break;
            case 1: samples[i] = (int16_t)(marker >> 16); break;
            case 2: samples[i] = (int16_t)s->block; break;
            default: samples[i] = (int16_t)(s->block * 1000 + i); break;
        }
    }
    ++s->block;
    s->frames += *count;
    *rms = 0.125f;
    return VM_AUDIO_READ_DATA;
}

uint32_t vm_audio_take_discontinuity(vm_audio_stream *s) {
    const char selected = mode();
    if (!s->discontinuity && ((s->block == 4 && selected == 'D') ||
        (s->block == BUFFERED_PAUSE_BLOCKS && selected == 'B'))) {
        s->discontinuity = true;
        return 1;
    }
    return 0;
}

int32_t vm_audio_begin_drain(vm_audio_stream *s, int32_t keep_warm) {
    const char selected = mode();
    if (selected == 'A' || selected == 'B') hang(selected);
    s->draining = true;
    return 0;
}

int32_t vm_audio_finish_drain(vm_audio_stream *s, int32_t keep_warm, uint32_t *flags) {
    if (s->draining && mode() == 'J') {
        pthread_t worker;
        if (pthread_create(&worker, NULL, join_target, NULL) != 0) abort();
        pthread_join(worker, NULL);
    }
    *flags = VM_AUDIO_CLEANUP_ALL;
    return 0;
}

int32_t vm_audio_stop(vm_audio_stream *s, char *error, size_t capacity) {
    return 0;
}

void vm_audio_destroy(vm_audio_stream *s) {
    if (mode() == 'D') hang('D');
    note(FIXTURE_DIR "/destroyed", 'D');
    vm_audio_wake_destroy(s->wake);
    close(s->graph_lock);
    free(s);
}

void vm_audio_set_dsp(vm_audio_stream *s, float gain, bool hpf, float hz, bool limiter) {
    if (mode() == 'W') note(FIXTURE_DIR "/dsp", 'W');
}

uint64_t vm_audio_dropped_blocks(vm_audio_stream *s) { return 0; }
uint64_t vm_audio_runtime_fault_count(vm_audio_stream *s) { return 0; }
int32_t vm_audio_runtime_fault_code(vm_audio_stream *s) { return 0; }
double vm_audio_source_sample_rate(vm_audio_stream *s) { return 48000; }
bool vm_audio_agc_enabled(vm_audio_stream *s) { return false; }
uint64_t vm_audio_first_pcm_latency_ns(vm_audio_stream *s) { return s->block ? 1000000 : 0; }

int32_t vm_audio_frame_stats(const vm_audio_stream *s, vm_audio_frame_stats_t *out) {
    *out = (vm_audio_frame_stats_t){.accepted_frames = s->frames, .drained_frames = s->frames};
    return 0;
}
