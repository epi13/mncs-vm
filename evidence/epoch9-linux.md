# Linux display stream

The native device_stream packets test passed with mncs-gen10 test using src, mncs-test/native and mncs-stdlib/library. It covers tick, printable input, resize, empty and malformed replies and decimal limits. The compiled stream artifact returned 9 on worker-03. Five frames were acknowledged on the Pi using the generated decimal decoder with the dummy SDL driver. The host still owns descriptors, SDL and transport.
