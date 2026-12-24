#version 450
// SPDX-License-Identifier: GPL-3.0-only
// A handheld's screen: separate cells with coloured subpixels that take a
// moment to change.
#include "common.inc"

layout(push_constant) uniform Push
{
    float GRID;
    float SUBPIXELS;
    float RESPONSE;
} param;

#pragma parameter GRID "Grid strength" 0.45 0.0 1.0 0.05
#pragma parameter SUBPIXELS "Subpixel strength" 0.25 0.0 1.0 0.05
#pragma parameter RESPONSE "Ghosting" 0.3 0.0 0.9 0.05

#include "vertex.inc"
layout(set = 0, binding = 3) uniform sampler2D OriginalHistory1;
layout(set = 0, binding = 4) uniform sampler2D OriginalHistory2;

void main()
{
    vec3 color = to_linear(texture(Source, uv).rgb);
    vec3 previous = to_linear(texture(OriginalHistory1, uv).rgb);
    vec3 older = to_linear(texture(OriginalHistory2, uv).rgb);
    color = mix(color, mix(previous, older, param.RESPONSE), param.RESPONSE);

    vec2 cell = fract(uv * global.SourceSize.xy);
    vec2 soft = max(global.SourceSize.xy * global.OutputSize.zw, 0.02);
    vec2 edge = smoothstep(vec2(0.0), soft, cell) * smoothstep(vec2(0.0), soft, 1.0 - cell);
    color *= mix(1.0, edge.x * edge.y, param.GRID);

    vec3 stripe = clamp(1.6 - abs(cell.x * 3.0 - vec3(0.5, 1.5, 2.5)), 0.0, 1.0);
    color *= mix(vec3(1.0), stripe * 1.5, param.SUBPIXELS);
    FragColor = vec4(to_display(color), 1.0);
}
