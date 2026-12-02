// C declarations visible to Swift (imported via -import-objc-header).
// `opacusr_ios_run` and `opacusr_ios_host_config_json` are #[no_mangle]
// pub extern "C" in crates/opacusr-ios.
#ifndef OPACUSR_BRIDGING_H
#define OPACUSR_BRIDGING_H

void opacusr_ios_run(void);

// JSON snapshot of the host settings (the BroadcastSpec contract) for
// the App-Group mirror consumed by the upload extension. The returned
// pointer is valid until the next call from any thread — copy
// immediately; null on a serialization failure.
const char *opacusr_ios_host_config_json(void);

#endif // OPACUSR_BRIDGING_H
