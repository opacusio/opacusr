// C declarations of the broadcast-host FFI (crates/opacusr-ios-broadcast,
// libopacusr_ios_broadcast.a) visible to Swift via -import-objc-header.
#ifndef OPACUSR_BROADCAST_H
#define OPACUSR_BROADCAST_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Start the host service from the mirrored BroadcastSpec JSON. Returns
// 0 on success, or one of: 1 (null arg), 2 (bad JSON), 3 (already
// running), 4 (no access password), 5 (spawn failure).
int opacusr_broadcast_start(const char *config_json);

// Push one BGRA video sample (ReplayKit's kCVPixelFormatType_32BGRA
// plane). `bytes_per_row` is the CVPixelBuffer stride. Returns 0 on
// success, nonzero on geometry errors (logged, never fatal).
int opacusr_broadcast_push_video(const uint8_t *data,
                                 size_t len,
                                 int width,
                                 int height,
                                 int bytes_per_row);

// Stop the host service (user ended the broadcast / system teardown).
void opacusr_broadcast_stop(void);

// Diagnostics JSON ({"running":…,"frames":…,"last_error":"…"}). The
// pointer is valid until the next call from any thread — copy
// immediately (String(cString:)).
const char *opacusr_broadcast_status_json(void);

#ifdef __cplusplus
}
#endif

#endif // OPACUSR_BROADCAST_H
