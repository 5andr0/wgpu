+++
category = "bug-fixes"
area = "dx12"
+++

Use unordered access barriers for atomic storage textures on Direct3D 12. This fixes invalid resource transitions when dispatching shaders that perform image atomics.
