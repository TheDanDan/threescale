// FSR 1 RCAS: sharpens the EASU intermediate (u1, rect-sized) into the pitched output (u0)
// at `rect`, black elsewhere.
cbuffer Params : register(b0)
{
    uint dst_width;
    uint dst_height;
    uint pitch_pixels;
    uint rect_x;
    uint rect_y;
    uint rect_width;
    uint rect_height;
    float sharpness_stops;
};

RWByteAddressBuffer destination : register(u0);
RWByteAddressBuffer intermediate : register(u1);

#define A_GPU 1
#define A_HLSL 1
#include "fsr1/ffx_a.h"

AF4 FsrRcasLoadF(ASU2 p)
{
    int x = clamp(p.x, 0, (int)rect_width - 1);
    int y = clamp(p.y, 0, (int)rect_height - 1);
    uint v = intermediate.Load((y * rect_width + x) * 4);
    return AF4(v & 255, (v >> 8) & 255, (v >> 16) & 255, 255) / 255.0;
}

void FsrRcasInputF(inout AF1 r, inout AF1 g, inout AF1 b) {}

#define FSR_RCAS_F 1
#include "fsr1/ffx_fsr1.h"

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= dst_width || id.y >= dst_height)
        return;
    uint colour = 0xff000000;
    if (id.x >= rect_x && id.x < rect_x + rect_width && id.y >= rect_y && id.y < rect_y + rect_height)
    {
        // FsrRcasCon only fills con.x for the 32-bit path.
        AU4 con = AU4(asuint(exp2(-sharpness_stops)), 0, 0, 0);
        AF1 r, g, b;
        FsrRcasF(r, g, b, AU2(id.x - rect_x, id.y - rect_y), con);
        uint3 v = (uint3)clamp(AF3(r, g, b) * 255.0 + 0.5, 0.0, 255.0);
        colour = v.r | (v.g << 8) | (v.b << 16) | 0xff000000;
    }
    destination.Store((id.y * pitch_pixels + id.x) * 4, colour);
}
