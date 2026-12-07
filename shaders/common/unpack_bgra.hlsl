// Unpacks a captured frame: u1 holds BGRA8 rows `pitch` words apart (a texture copied
// into a buffer, rows 256-byte aligned); u0 receives tight RGBA8, alpha forced to 255,
// exactly as the CPU capture path writes it.
cbuffer Params : register(b0)
{
    uint width;
    uint height;
    uint pitch; // in 4-byte words
};

RWByteAddressBuffer destination : register(u0);
RWByteAddressBuffer source : register(u1);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= width || id.y >= height)
        return;
    uint bgra = source.Load((id.y * pitch + id.x) * 4);
    uint rgba = ((bgra >> 16) & 0xff) | (bgra & 0xff00) | ((bgra & 0xff) << 16) | 0xff000000;
    destination.Store((id.y * width + id.x) * 4, rgba);
}
