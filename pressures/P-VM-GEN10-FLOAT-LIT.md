# P-VM-GEN10-FLOAT-LIT: Gen-10 compiler traps on non-zero `f64` source literals

- **Discovered during**: Gen-10 native conversion of `mncs-vm` (`tests/native/scalar_tests.mncs`)
- **Responsible surface**: `mncs-compiler` (`decl_lex.mncs` float literal parsing in `stage3.elf`)
- **Observed behavior**: Compiling any `mncs 0.19` function containing a non-zero floating-point literal (`1.0`, `2.0`, `1.5`, `0.5`) with `.build/gen10/stage3.elf` terminates with C11 runtime trap exit code `42`. The literal `0.0` and `(u64_val as f64)` conversions succeed with exit code `0`.

## Minimal native reproducer

```mncs
mncs 0.19;
module mncs.vm.pressure.float_lit;

fn repro() -> (result: f64) {
    return 1.0;
}
```

## Workaround status

Native `mncs-vm` tests construct non-zero `f64` test operands via `(n as f64)` conversions while the compiler campaign resolves the `stage3.elf` float-literal parser trap.
