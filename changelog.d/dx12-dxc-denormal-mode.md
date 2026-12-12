+++
category = "added"
area = "dx12"
+++

Added `Dx12BackendOptions::dxc_denormal_mode` to control how DXC handles `f32` subnormal values in generated and passthrough HLSL. The default (`None`) leaves compiler arguments unchanged. Explicit modes require DXC and shader model 6.2 or later.
