// One thread per 8x8 block: best motion vector from `from` to `to` at one level.
#include "flow_common.hlsli"

cbuffer Params : register(b0)
{
    int width;
    int height;
    int cols;
    int rows;
    int prior_cols;
    int prior_rows;
    uint has_prior;
    uint subpixel;
};

RWStructuredBuffer<float> from_plane : register(u0);
RWStructuredBuffer<float> to_plane : register(u1);
RWStructuredBuffer<float2> prior : register(u2);
RWStructuredBuffer<float2> flow : register(u3);

float block_sad(int x0, int y0, int dx, int dy)
{
    float sum = 0.0;
    for (int y = y0; y < y0 + BLOCK; y++)
    {
        for (int x = x0; x < x0 + BLOCK; x++)
        {
            sum += abs(plane_get(from_plane, width, height, x, y) - plane_get(to_plane, width, height, x + dx, y + dy));
        }
    }
    return sum;
}

float parabola(float left, float centre, float right)
{
    float curvature = left - 2.0 * centre + right;
    if (curvature <= 1.1920929e-7)
        return 0.0;
    return clamp((left - right) / (2.0 * curvature), -0.5, 0.5);
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    int col = (int)id.x;
    int row = (int)id.y;
    if (col >= cols || row >= rows)
        return;
    int x0 = col * BLOCK;
    int y0 = row * BLOCK;

    float2 guess = float2(0.0, 0.0);
    if (has_prior != 0)
    {
        float half_block = BLOCK / 2.0;
        guess = field_sample(prior, prior_cols, prior_rows, (x0 + half_block) / 2.0, (y0 + half_block) / 2.0) * 2.0;
    }
    int gx = (int)round_away(guess.x);
    int gy = (int)round_away(guess.y);

    int2 best = int2(0, 0);
    // Zero motion is tried first and wins ties, so static overlays stay put.
    float best_cost = block_sad(x0, y0, 0, 0);

    for (int dy = gy - SEARCH_RADIUS; dy <= gy + SEARCH_RADIUS; dy++)
    {
        for (int dx = gx - SEARCH_RADIUS; dx <= gx + SEARCH_RADIUS; dx++)
        {
            int moved = min(abs(dx - gx) + abs(dy - gy), abs(dx) + abs(dy));
            float c = block_sad(x0, y0, dx, dy) + SMOOTHNESS * BLOCK * moved;
            if (c < best_cost)
            {
                best_cost = c;
                best = int2(dx, dy);
            }
        }
    }
    for (int zy = -ZERO_SEARCH_RADIUS; zy <= ZERO_SEARCH_RADIUS; zy++)
    {
        for (int zx = -ZERO_SEARCH_RADIUS; zx <= ZERO_SEARCH_RADIUS; zx++)
        {
            if (abs(zx - gx) > SEARCH_RADIUS || abs(zy - gy) > SEARCH_RADIUS)
            {
                int moved = min(abs(zx - gx) + abs(zy - gy), abs(zx) + abs(zy));
                float c = block_sad(x0, y0, zx, zy) + SMOOTHNESS * BLOCK * moved;
                if (c < best_cost)
                {
                    best_cost = c;
                    best = int2(zx, zy);
                }
            }
        }
    }

    float centre = block_sad(x0, y0, best.x, best.y);
    float2 vector_out = float2(best);
    if (subpixel != 0 && centre > 0.0)
    {
        vector_out.x += parabola(block_sad(x0, y0, best.x - 1, best.y), centre, block_sad(x0, y0, best.x + 1, best.y));
        vector_out.y += parabola(block_sad(x0, y0, best.x, best.y - 1), centre, block_sad(x0, y0, best.x, best.y + 1));
    }
    flow[row * cols + col] = vector_out;
}
