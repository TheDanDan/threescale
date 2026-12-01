// Halve a luma plane after a [1 2 2 1] binomial blur in each direction.
#include "flow_common.hlsli"

cbuffer Params : register(b0)
{
    int src_width;
    int src_height;
    int dst_width;
    int dst_height;
};

RWStructuredBuffer<float> source : register(u0);
RWStructuredBuffer<float> destination : register(u1);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    int x = (int)id.x;
    int y = (int)id.y;
    if (x >= dst_width || y >= dst_height)
        return;
    const float weights[4] = { 1.0, 2.0, 2.0, 1.0 };
    float sum = 0.0;
    for (int dy = 0; dy < 4; dy++)
    {
        for (int dx = 0; dx < 4; dx++)
        {
            sum += weights[dx] * weights[dy] * plane_get(source, src_width, src_height, 2 * x + dx - 1, 2 * y + dy - 1);
        }
    }
    destination[y * dst_width + x] = sum / 36.0;
}
