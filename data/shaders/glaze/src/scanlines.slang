#version 450
// SPDX-License-Identifier: GPL-3.0-only
#include "common.inc"

layout(push_constant) uniform Push
{
    float STRENGTH;
    float THICKNESS;
} param;

#pragma parameter STRENGTH "Scanline strength" 0.5 0.0 1.0 0.05
#pragma parameter THICKNESS "Scanline thickness" 0.5 0.1 0.9 0.05

#include "vertex.inc"

void main()
{
    vec3 color = to_linear(texture(Source, uv).rgb);
    float along = fract(uv.y * global.SourceSize.y);
    // Soft edges one output pixel wide, so uneven scales do not shimmer.
    float soft = global.SourceSize.y * global.OutputSize.w;
    float gap = smoothstep(1.0 - param.THICKNESS - soft * 0.5,
                           1.0 - param.THICKNESS + soft * 0.5, along);
    FragColor = vec4(to_display(color * (1.0 - gap * param.STRENGTH)), 1.0);
}
