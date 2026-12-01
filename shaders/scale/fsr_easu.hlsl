// FSR 1 EASU: edge-adaptive upscale of a packed RGBA8 frame (u1) into a tightly packed
// rect-sized intermediate (u0). RCAS then sharpens it into the output.
cbuffer Params : register(b0)
{
    uint src_width;
    uint src_height;
    uint out_width;
    uint out_height;
};

RWByteAddressBuffer intermediate : register(u0);
RWByteAddressBuffer source : register(u1);

#define A_GPU 1
#define A_HLSL 1
#include "fsr1/ffx_a.h"

float3 load_rgb(int x, int y)
{
    x = clamp(x, 0, (int)src_width - 1);
    y = clamp(y, 0, (int)src_height - 1);
    uint p = source.Load((y * src_width + x) * 4);
    return float3(p & 255, (p >> 8) & 255, (p >> 16) & 255) / 255.0;
}

// Emulates Texture2D.Gather{Red,Green,Blue} with clamp addressing. EASU only gathers at
// texel corners, so p * size is a whole number and the 2x2 footprint starts one texel up-left.
float3 gather_texel(AF2 p, int i)
{
    int x0 = (int)round(p.x * src_width) - 1;
    int y0 = (int)round(p.y * src_height) - 1;
    // Gather order: x = (0,1), y = (1,1), z = (1,0), w = (0,0).
    int2 offsets[4] = { int2(0, 1), int2(1, 1), int2(1, 0), int2(0, 0) };
    return load_rgb(x0 + offsets[i].x, y0 + offsets[i].y);
}

AF4 FsrEasuRF(AF2 p) { return AF4(gather_texel(p, 0).r, gather_texel(p, 1).r, gather_texel(p, 2).r, gather_texel(p, 3).r); }
AF4 FsrEasuGF(AF2 p) { return AF4(gather_texel(p, 0).g, gather_texel(p, 1).g, gather_texel(p, 2).g, gather_texel(p, 3).g); }
AF4 FsrEasuBF(AF2 p) { return AF4(gather_texel(p, 0).b, gather_texel(p, 1).b, gather_texel(p, 2).b, gather_texel(p, 3).b); }

#define FSR_EASU_F 1
#include "fsr1/ffx_fsr1.h"

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= out_width || id.y >= out_height)
        return;
    AU4 con0, con1, con2, con3;
    FsrEasuCon(con0, con1, con2, con3, src_width, src_height, src_width, src_height, out_width, out_height);
    AF3 colour;
    FsrEasuF(colour, id.xy, con0, con1, con2, con3);
    uint3 v = (uint3)clamp(colour * 255.0 + 0.5, 0.0, 255.0);
    intermediate.Store((id.y * out_width + id.x) * 4, v.r | (v.g << 8) | (v.b << 16) | 0xff000000);
}
