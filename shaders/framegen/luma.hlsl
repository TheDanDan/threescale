// RGBA8 frame (packed u32 per pixel) to BT.601 luma, optionally shrunk: each output
// pixel is the mean luma of a divisor x divisor box of source pixels (clamped at the
// edges). With divisor 1 it is the plain per-pixel luma.
cbuffer Params : register(b0)
{
    uint width;      // output (flow) size
    uint height;
    uint src_width;  // frame size
    uint src_height;
    uint divisor;
};

RWStructuredBuffer<float> luma : register(u0);
RWByteAddressBuffer frame : register(u1);

float pixel_luma(uint x, uint y)
{
    uint p = frame.Load((y * src_width + x) * 4);
    float r = (float)(p & 255);
    float g = (float)((p >> 8) & 255);
    float b = (float)((p >> 16) & 255);
    return 0.299 * r + 0.587 * g + 0.114 * b;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= width || id.y >= height)
        return;
    float sum = 0.0;
    for (uint j = 0; j < divisor; j++)
    {
        for (uint i = 0; i < divisor; i++)
        {
            uint x = min(id.x * divisor + i, src_width - 1);
            uint y = min(id.y * divisor + j, src_height - 1);
            sum += pixel_luma(x, y);
        }
    }
    luma[id.y * width + id.x] = sum / (float)(divisor * divisor);
}
