void main()
{
    vec2 step_uv = DIRECTION * global.SourceSize.zw;
    vec3 sum = vec3(0.0);
    float total = 0.0;
    for (int i = -4; i <= 4; i++) {
        float weight = exp(-float(i * i) / 8.0);
        sum += texture(Source, uv + step_uv * float(i)).rgb * weight;
        total += weight;
    }
    FragColor = vec4(sum / total, 1.0);
}
