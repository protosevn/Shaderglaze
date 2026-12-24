#version 450
// SPDX-License-Identifier: GPL-3.0-only
// An aperture-grille television: beam-shaped scanlines that widen with
// brightness, a phosphor mask in output pixels, halation and a curved tube.
#include "common.inc"

layout(push_constant) uniform Push
{
    float CURVE;
    float SCANLINES;
    float SHARPNESS;
    float MASK;
    float MASK_WIDTH;
    float GLOW;
    float BRIGHTNESS;
    float VIGNETTE;
} param;

#pragma parameter TUBE "[ Tube ]" 0.0 0.0 0.0 0.0
#pragma parameter CURVE "Curvature" 0.25 0.0 1.0 0.05
#pragma parameter VIGNETTE "Vignette" 0.25 0.0 1.0 0.05
#pragma parameter BEAM "[ Beam ]" 0.0 0.0 0.0 0.0
#pragma parameter SCANLINES "Scanline strength" 0.7 0.0 1.0 0.05
#pragma parameter SHARPNESS "Horizontal sharpness" 0.5 0.0 1.0 0.05
#pragma parameter GLOW "Glow" 0.12 0.0 1.0 0.02
#pragma parameter BRIGHTNESS "Brightness" 1.35 0.5 3.0 0.05
#pragma parameter PHOSPHORS "[ Phosphors ]" 0.0 0.0 0.0 0.0
#pragma parameter MASK "Mask strength" 0.35 0.0 1.0 0.05
#pragma parameter MASK_WIDTH "Mask width" 1.0 1.0 4.0 1.0

#include "vertex.inc"
layout(set = 0, binding = 3) uniform sampler2D Linear;

vec2 bend(vec2 position)
{
    vec2 centered = position * 2.0 - 1.0;
    vec2 other = centered.yx * centered.yx;
    centered *= 1.0 + other * vec2(0.06, 0.08) * param.CURVE * 2.0;
    return centered * 0.5 + 0.5;
}

// One scanline, sampled with an adjustable transition between texels.
vec3 line_color(float x, float line)
{
    vec2 size = global.OriginalSize.xy;
    float at = x * size.x - 0.5;
    float texel = floor(at);
    float blend = at - texel;
    float width = mix(0.5, 0.12, param.SHARPNESS);
    blend = smoothstep(0.5 - width, 0.5 + width, blend);
    float y = (line + 0.5) / size.y;
    vec3 left = texture(Linear, vec2((texel + 0.5) / size.x, y)).rgb;
    vec3 right = texture(Linear, vec2((texel + 1.5) / size.x, y)).rgb;
    return mix(left, right, blend);
}

vec3 beam(vec3 color, float distance)
{
    // Bright parts of the picture have a fatter beam.
    vec3 width = mix(vec3(0.28), vec3(0.5), sqrt(clamp(color, 0.0, 1.0)));
    vec3 shape = exp(-0.5 * pow(vec3(distance) / width, vec3(2.0)));
    return color * mix(vec3(1.0), shape, param.SCANLINES);
}

vec3 mask(vec2 pixel)
{
    int stripe = int(mod(floor(pixel.x / param.MASK_WIDTH), 3.0));
    vec3 lit = vec3(stripe == 0, stripe == 1, stripe == 2);
    return mix(vec3(1.0), lit * 1.6 + 0.35, param.MASK);
}

void main()
{
    vec2 position = bend(uv);
    vec2 inside = step(vec2(0.0), position) * step(position, vec2(1.0));
    if (inside.x * inside.y == 0.0) {
        FragColor = vec4(0.0, 0.0, 0.0, 1.0);
        return;
    }

    float at = position.y * global.OriginalSize.y - 0.5;
    float line = floor(at);
    float offset = at - line;
    vec3 color = beam(line_color(position.x, line), offset)
               + beam(line_color(position.x, line + 1.0), 1.0 - offset) * param.SCANLINES;
    if (param.SCANLINES < 1.0) {
        // Without scanlines the two lines cross-fade instead of adding up.
        vec3 plain = mix(line_color(position.x, line), line_color(position.x, line + 1.0),
                         smoothstep(0.35, 0.65, offset));
        color = mix(plain, color, param.SCANLINES);
    }

    color *= mask(uv * global.OutputSize.xy);
    color += texture(Source, position).rgb * param.GLOW;
    color *= param.BRIGHTNESS;

    vec2 edge = position * (1.0 - position);
    color *= mix(1.0, clamp(pow(edge.x * edge.y * 16.0, 0.25), 0.0, 1.0), param.VIGNETTE);
    FragColor = vec4(to_display(color), 1.0);
}
