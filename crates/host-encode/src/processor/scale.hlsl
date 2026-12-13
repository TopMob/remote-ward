Texture2D<float4> desktop : register(t0);
SamplerState linearClamp : register(s0);
#ifdef CHROMA
RWTexture2D<unorm float2> plane : register(u0);
#else
RWTexture2D<unorm float> plane : register(u0);
#endif

// Four bilinear taps over the destination footprint suppress aliasing on thin lines.
float3 filtered(float2 center, float2 footprint) {
    float2 d = footprint * 0.25;
    return 0.25 * (
        desktop.SampleLevel(linearClamp, center - d, 0).rgb +
        desktop.SampleLevel(linearClamp, center + d, 0).rgb +
        desktop.SampleLevel(linearClamp, center + float2(d.x, -d.y), 0).rgb +
        desktop.SampleLevel(linearClamp, center + float2(-d.x, d.y), 0).rgb);
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint2 size;
    plane.GetDimensions(size.x, size.y);
    if (any(id.xy >= size)) return;
    float2 stepUV = 1.0 / float2(size);
#ifdef CHROMA
    // Left-sited 4:2:0, aligned with the first luma column and between rows.
    float2 center = (id.xy + float2(0.25, 0.5)) * stepUV;
#else
    float2 center = (id.xy + 0.5) * stepUV;
#endif
    float3 rgb = filtered(center, stepUV);
    float y = dot(rgb, float3(0.2126, 0.7152, 0.0722));
#ifdef CHROMA
    plane[id.xy] = (128.0 + 112.0 * (rgb.br - y) / float2(0.9278, 0.7874)) / 255.0;
#else
    plane[id.xy] = (16.0 + 219.0 * y) / 255.0;
#endif
}
