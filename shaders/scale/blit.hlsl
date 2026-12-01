// Nearest (mode 0) or bilinear (mode 1) scaling of a packed RGBA8 frame into a pitched
// output, placed in `rect` with black elsewhere.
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
    uint mode;
};

RWByteAddressBuffer destination : register(u0);
RWByteAddressBuffer source : register(u1);

float4 texel(int x, int y)
{
    x = clamp(x, 0, (int)src_width - 1);
    y = clamp(y, 0, (int)src_height - 1);
    uint p = source.Load((y * src_width + x) * 4);
    return float4(p & 255, (p >> 8) & 255, (p >> 16) & 255, 255);
}

uint pack(float4 c)
{
    uint4 v = (uint4)clamp(c + 0.5, 0.0, 255.0);
    return v.r | (v.g << 8) | (v.b << 16) | 0xff000000;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= dst_width || id.y >= dst_height)
        return;
    uint colour = 0xff000000;
    if (id.x >= rect_x && id.x < rect_x + rect_width && id.y >= rect_y && id.y < rect_y + rect_height)
    {
        uint ox = id.x - rect_x;
        uint oy = id.y - rect_y;
        if (mode == 0)
        {
            // Pixel-centre mapping: floor((o + 0.5) * src / rect), exact in integers.
            uint sx = min((2 * ox + 1) * src_width / (2 * rect_width), src_width - 1);
            uint sy = min((2 * oy + 1) * src_height / (2 * rect_height), src_height - 1);
            colour = source.Load((sy * src_width + sx) * 4) | 0xff000000;
        }
        else
        {
            float fx = (ox + 0.5) * src_width / rect_width - 0.5;
            float fy = (oy + 0.5) * src_height / rect_height - 0.5;
            int x0 = (int)floor(fx);
            int y0 = (int)floor(fy);
            float wx = fx - x0;
            float wy = fy - y0;
            float4 top = lerp(texel(x0, y0), texel(x0 + 1, y0), wx);
            float4 bottom = lerp(texel(x0, y0 + 1), texel(x0 + 1, y0 + 1), wx);
            colour = pack(lerp(top, bottom, wy));
        }
    }
    destination.Store((id.y * pitch_pixels + id.x) * 4, colour);
}
