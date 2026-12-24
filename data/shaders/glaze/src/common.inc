// SPDX-License-Identifier: GPL-3.0-only
// Shared by all Glaze shaders: sizes, matrices and the vertex stage.

layout(std140, set = 0, binding = 0) uniform UBO
{
    mat4 MVP;
    vec4 SourceSize;
    vec4 OriginalSize;
    vec4 OutputSize;
    uint FrameCount;
} global;

vec3 to_linear(vec3 color) { return pow(color, vec3(2.2)); }
vec3 to_display(vec3 color) { return pow(max(color, 0.0), vec3(1.0 / 2.2)); }
