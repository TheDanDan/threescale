// 3x3 median of the finest flow field, kept only where it matches nearly as well.
#include "flow_common.hlsli"

cbuffer Params : register(b0)
{
    int width;
    int height;
    int cols;
    int rows;
};

RWStructuredBuffer<float2> field : register(u0);
RWStructuredBuffer<float> from_plane : register(u1);
RWStructuredBuffer<float> to_plane : register(u2);
RWStructuredBuffer<float2> filtered : register(u3);

float block_sad_at(int x0, int y0, float2 v)
{
    float sum = 0.0;
    for (int y = y0; y < y0 + BLOCK; y++)
    {
        for (int x = x0; x < x0 + BLOCK; x++)
        {
            sum += abs(plane_get(from_plane, width, height, x, y) - plane_sample(to_plane, width, height, x + v.x, y + v.y));
        }
    }
    return sum;
}

float median9(float values[9])
{
    for (int i = 1; i < 9; i++)
    {
        float v = values[i];
        int j = i - 1;
        while (j >= 0 && values[j] > v)
        {
            values[j + 1] = values[j];
            j--;
        }
        values[j + 1] = v;
    }
    return values[4];
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    int col = (int)id.x;
    int row = (int)id.y;
    if (col >= cols || row >= rows)
        return;
    float xs[9];
    float ys[9];
    int i = 0;
    for (int dr = -1; dr <= 1; dr++)
    {
        for (int dc = -1; dc <= 1; dc++)
        {
            float2 v = field_at(field, cols, rows, col + dc, row + dr);
            xs[i] = v.x;
            ys[i] = v.y;
            i++;
        }
    }
    float2 median = float2(median9(xs), median9(ys));
    float2 own = field_at(field, cols, rows, col, row);
    int x0 = col * BLOCK;
    int y0 = row * BLOCK;
    bool fits = block_sad_at(x0, y0, median) <= MEDIAN_TOLERANCE * block_sad_at(x0, y0, own) + 1.0;
    filtered[row * cols + col] = fits ? median : own;
}
