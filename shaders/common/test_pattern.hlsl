// Deterministic integer pattern used by the golden-image test.
// Pure integer math so every device, WARP included, produces identical bytes.

cbuffer Size : register(b0)
{
    uint width;
    uint height;
};

RWByteAddressBuffer output : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= width || id.y >= height)
        return;

    uint r = (id.x * 255) / (width - 1);
    uint g = (id.y * 255) / (height - 1);
    uint b = ((id.x / 8) + (id.y / 8)) % 2 == 0 ? 255 : 0;
    uint a = 255;

    output.Store((id.y * width + id.x) * 4, r | (g << 8) | (b << 16) | (a << 24));
}
