# Native display header codec

The stream module now handles frame and layer headers in both directions. Each header has three or eight unsigned 24-bit values, separated by single spaces and terminated by LF. Encoding rejects bad counts and overflow with an empty sequence. Decoding yields field plus one only after validating the full header, or zero on refusal. The packed cursor reserves 25 bits each for the decimal state and result, starting at bits 0 and 28, and stores the field index at bit 56.

The two tests in tests/native/device_stream_tests.mncs passed with mncs-gen10 test, using src, mncs-test/native and mncs-stdlib/library. Alpine TestDeviceStream compared 314 VM and generated decoder results against independent expected values, including the maximum 72-byte header. The Pi rejected a leading zero and acknowledged five rendered frames with the SDL dummy driver. The C provider still owns bounded line reads and SDL I/O.
