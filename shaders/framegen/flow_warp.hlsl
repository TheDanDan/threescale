// One thread per output pixel: occlusion-aware bidirectional warp at time t.
// The flow fields may be computed on a frame shrunk by `divisor`; positions are scaled
// down to look them up and the vectors scaled back up. With divisor 1 this is exact.
#include "flow_common.hlsli"

cbuffer Params : register(b0)
{
    int width;   // frame size
    int height;
    int cols;    // flow field size, in blocks of the shrunk frame
    int rows;
    float t;
    float divisor;
};

RWStructuredBuffer<float2> forward : register(u0);
RWStructuredBuffer<float2> backward : register(u1);
RWByteAddressBuffer output : register(u2);
RWByteAddressBuffer previous_frame : register(u3);
RWByteAddressBuffer next_frame : register(u4);

static const float CONSISTENCY_SCALE = 1.0;

float4 texel(RWByteAddressBuffer frame, int x, int y)
{
    uint p = frame.Load((y * width + x) * 4);
    return float4(p & 255, (p >> 8) & 255, (p >> 16) & 255, p >> 24);
}

float4 sample_rgba(RWByteAddressBuffer frame, float x, float y)
{
    float fx = clamp(x - 0.5, 0.0, width - 1.0);
    float fy = clamp(y - 0.5, 0.0, height - 1.0);
    int x0 = (int)floor(fx);
    int y0 = (int)floor(fy);
    int x1 = min(x0 + 1, width - 1);
    int y1 = min(y0 + 1, height - 1);
    float wx = fx - x0;
    float wy = fy - y0;
    float4 top = texel(frame, x0, y0) * (1.0 - wx) + texel(frame, x1, y0) * wx;
    float4 bottom = texel(frame, x0, y1) * (1.0 - wx) + texel(frame, x1, y1) * wx;
    return top * (1.0 - wy) + bottom * wy;
}

// Flow vector at frame position (x, y), in frame pixels.
float2 flow_at(RWStructuredBuffer<float2> field, float x, float y)
{
    return field_sample(field, cols, rows, x / divisor, y / divisor) * divisor;
}

float round_trip_error(bool forward_first, float x, float y)
{
    float2 v = forward_first ? flow_at(forward, x, y) : flow_at(backward, x, y);
    float2 w = forward_first ? flow_at(backward, x + v.x, y + v.y) : flow_at(forward, x + v.x, y + v.y);
    return length(v + w);
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    int x = (int)id.x;
    int y = (int)id.y;
    if (x >= width || y >= height)
        return;
    float s = 1.0 - t;
    float px = x + 0.5;
    float py = y + 0.5;
    float2 f01 = flow_at(forward, px, py);
    float2 f10 = flow_at(backward, px, py);
    float2 to_prev = -s * t * f01 + t * t * f10;
    float2 to_next = s * s * f01 - t * s * f10;
    float2 q0 = float2(px, py) + to_prev;
    float2 q1 = float2(px, py) + to_next;

    float e0 = round_trip_error(true, q0.x, q0.y) / CONSISTENCY_SCALE;
    float e1 = round_trip_error(false, q1.x, q1.y) / CONSISTENCY_SCALE;
    bool in0 = q0.x >= 0.0 && q0.y >= 0.0 && q0.x <= width && q0.y <= height;
    bool in1 = q1.x >= 0.0 && q1.y >= 0.0 && q1.x <= width && q1.y <= height;
    float r0 = 1.0 / (1.0 + e0 * e0);
    float r1 = 1.0 / (1.0 + e1 * e1);
    float w0 = s * r0;
    float w1 = t * r1;
    if (in0 && !in1)
    {
        w0 = 1.0;
        w1 = 0.0;
    }
    else if (!in0 && in1)
    {
        w0 = 0.0;
        w1 = 1.0;
    }

    float4 c0 = sample_rgba(previous_frame, q0.x, q0.y);
    float4 c1 = sample_rgba(next_frame, q1.x, q1.y);
    float4 v = clamp(floor((w0 * c0 + w1 * c1) / (w0 + w1) + 0.5), 0.0, 255.0);
    uint4 c = (uint4)v;
    output.Store((y * width + x) * 4, c.r | (c.g << 8) | (c.b << 16) | (c.a << 24));
}
