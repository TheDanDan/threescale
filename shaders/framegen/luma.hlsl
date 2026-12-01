// RGBA8 frame (packed u32 per pixel) to BT.601 luma.
cbuffer Params : register(b0)
{
    uint width;
    uint height;
};

RWStructuredBuffer<float> luma : register(u0);
RWByteAddressBuffer frame : register(u1);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= width || id.y >= height)
        return;
    uint i = id.y * width + id.x;
    uint p = frame.Load(i * 4);
    float r = (float)(p & 255);
    float g = (float)((p >> 8) & 255);
    float b = (float)((p >> 16) & 255);
    luma[i] = 0.299 * r + 0.587 * g + 0.114 * b;
}
