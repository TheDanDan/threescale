// Nearest-neighbour blit of a packed RGBA8 frame into a pitched output, letterboxed
// into `rect` with black elsewhere. PR 5 replaces the sampling with real scalers.
cbuffer Params : register(b0)
{
    uint src_width;
    uint src_height;
    uint dst_width;
    uint dst_height;
    uint pitch_pixels;
    uint rect_x;
    uint rect_y;
    uint rect_width;
    uint rect_height;
};

ByteAddressBuffer source : register(t0);
RWByteAddressBuffer destination : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= dst_width || id.y >= dst_height)
        return;
    uint colour = 0xff000000;
    if (id.x >= rect_x && id.x < rect_x + rect_width && id.y >= rect_y && id.y < rect_y + rect_height)
    {
        uint sx = min((id.x - rect_x) * src_width / rect_width, src_width - 1);
        uint sy = min((id.y - rect_y) * src_height / rect_height, src_height - 1);
        colour = source.Load((sy * src_width + sx) * 4) | 0xff000000;
    }
    destination.Store((id.y * pitch_pixels + id.x) * 4, colour);
}
