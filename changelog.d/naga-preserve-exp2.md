+++
category = "added"
area = "naga"
+++

Added `ArithmeticControl::Exp2F32NoRefactoringV1` for scalar `f32` Exp2 results in SPIR-V and DXC-compatible HLSL. SPIR-V output uses explicit `FloatControls2` defaults and translates floating-point `NoContraction` decorations to equivalent fast-math masks. SPIR-V input requires `front::spv::Options::preserve_arithmetic_controls` for `FloatControls2` and rejects defaults and masks it cannot preserve. Unsupported output targets reject the control.
