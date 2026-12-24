#version 450
// SPDX-License-Identifier: GPL-3.0-only
// A worn video tape: smeared colour, jittering lines, noise and a tracking
// error that drifts up the screen.
#include "common.inc"

layout(push_constant) uniform Push
{
    float SMEAR;
    float JITTER;
    float NOISE;
    float TRACKING;
} param;

#pragma parameter SMEAR "Colour smear" 0.5 0.0 1.0 0.05
#pragma parameter JITTER "Line jitter" 0.3 0.0 1.0 0.05
#pragma parameter NOISE "Noise" 0.3 0.0 1.0 0.05
#pragma parameter TRACKING "Tracking error" 0.4 0.0 1.0 0.05

#include "vertex.inc"

float hash(vec2 p)
{
    p = fract(p * vec2(123.34, 456.21));
    p += dot(p, p + 45.32);
    return fract(p.x * p.y);
}

const mat3 TO_YIQ = mat3(0.299, 0.596, 0.211, 0.587, -0.274, -0.523, 0.114, -0.322, 0.312);
const mat3 TO_RGB = mat3(1.0, 1.0, 1.0, 0.956, -0.272, -1.106, 0.621, -0.647, 1.703);

void main()
{
    float time = float(global.FrameCount % 36000u);
    vec2 texel = global.SourceSize.zw;
    float line = floor(uv.y * global.SourceSize.y);

    float band = fract(uv.y + time * 0.0017);
    float torn = smoothstep(0.93, 1.0, band) * param.TRACKING;
    float shift = (hash(vec2(line, time)) - 0.5) * 2.0 * param.JITTER
                + (hash(vec2(line, time * 0.5)) - 0.3) * 24.0 * torn;
    vec2 position = uv + vec2(shift * texel.x, 0.0);

    float luma = (TO_YIQ * texture(Source, position).rgb).x;
    luma = mix(luma, (TO_YIQ * texture(Source, position - vec2(texel.x, 0.0)).rgb).x, 0.3);
    vec2 chroma = vec2(0.0);
    for (int i = 0; i < 8; i++) {
        vec2 offset = vec2(float(i) * texel.x * param.SMEAR * 1.5, 0.0);
        chroma += (TO_YIQ * texture(Source, position - offset).rgb).yz;
    }
    chroma /= 8.0;

    float grain = hash(floor(uv * global.SourceSize.xy) + time) - 0.5;
    luma += grain * param.NOISE * 0.25;
    luma += step(0.985, hash(vec2(floor(uv.x * 90.0), line + time))) * torn;
    chroma *= 1.0 - torn;
    FragColor = vec4(clamp(TO_RGB * vec3(luma, chroma), 0.0, 1.0), 1.0);
}
