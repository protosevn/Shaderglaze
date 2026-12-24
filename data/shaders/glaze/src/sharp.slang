#version 450
// SPDX-License-Identifier: GPL-3.0-only
// Square pixels at any scale: only the edges between them are blended.
#include "common.inc"
#include "vertex.inc"

void main()
{
    vec2 scale = max(global.OutputSize.xy * global.SourceSize.zw, 1.0);
    vec2 at = uv * global.SourceSize.xy - 0.5;
    vec2 texel = floor(at);
    vec2 blend = clamp((at - texel - 0.5) * scale + 0.5, 0.0, 1.0);
    vec2 position = (texel + 0.5 + blend) * global.SourceSize.zw;
    FragColor = vec4(texture(Source, position).rgb, 1.0);
}
