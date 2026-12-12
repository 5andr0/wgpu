+++
category = "added"
area = "naga"
+++

Added `Function::expression_controls` and `ArithmeticControl::NoContraction` to preserve SPIR-V `NoContraction` on supported scalar and vector arithmetic and dot products through compaction and SPIR-V output. Set `front::spv::Options::preserve_arithmetic_controls` to opt in when reading SPIR-V. GLSL 4.00+, ESSL 3.20+ and HLSL shader model 6+ (DXC) isolate controlled operations in helpers. Other text targets reject reachable controls.
