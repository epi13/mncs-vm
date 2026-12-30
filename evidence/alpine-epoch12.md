# Device stream grid

All three device_stream tests passed with mncs-gen10 test against src, mncs-test/native and mncs-stdlib/library. The row operation accepts at most 128 scalar values and emits a 128-byte space-padded row. Nonprintable and non-ASCII scalars each occupy one question mark cell. The Alpine grid and five-frame desktop tests passed. The provider still decodes UTF-8 and bounds the row count.
