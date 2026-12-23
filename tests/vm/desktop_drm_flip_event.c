/* SPDX-License-Identifier: MIT */
/* Build with cc tests/vm/desktop_drm_flip_event.c -o /tmp/test-flip-event. */
#include <assert.h>
#include <sys/socket.h>

#define main desktop_drm_smoke_main
#include "../../tools/desktop_drm_smoke.c"
#undef main

int main(void)
{
	const uint64_t cookie = 0x1122334455667788ULL;
	struct drm_event_vblank events[] = {
		{ .base = { DRM_EVENT_VBLANK, sizeof(events[0]) }, .user_data = cookie },
		{ .base = { DRM_EVENT_FLIP_COMPLETE, sizeof(events[0]) }, .user_data = 1 },
		{ .base = { DRM_EVENT_FLIP_COMPLETE, sizeof(events[0]) }, .user_data = cookie },
	};
	int fds[2];

	assert(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, fds) == 0);
	/* All events already queued in a single DRM read. */
	assert(write(fds[0], events, sizeof(events)) == sizeof(events));
	assert(wait_drm_flip_event(fds[1], 100, cookie));

	/* The requested event is the only one in a later read. */
	assert(write(fds[0], events, 2 * sizeof(events[0])) == 2 * sizeof(events[0]));
	assert(write(fds[0], &events[2], sizeof(events[2])) == sizeof(events[2]));
	assert(wait_drm_flip_event(fds[1], 100, cookie));

	/* Matching type or cookie alone must not satisfy the wait. */
	assert(write(fds[0], events, 2 * sizeof(events[0])) == 2 * sizeof(events[0]));
	assert(!wait_drm_flip_event(fds[1], 10, cookie));
	close(fds[0]);
	assert(!wait_drm_flip_event(fds[1], 100, cookie));
	close(fds[1]);
	return 0;
}
