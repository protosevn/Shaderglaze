#version 450
// SPDX-License-Identifier: GPL-3.0-only
#include "common.inc"
#include "vertex.inc"

void main()
{
    FragColor = vec4(to_linear(texture(Source, uv).rgb), 1.0);
}
