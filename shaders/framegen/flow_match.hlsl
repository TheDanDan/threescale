// Best motion vector for one 8x8 block from `from` to `to` at one level. One thread
// group per block: the 64 threads share the candidates, reading pixels from groupshared
// copies of the block and of both search windows, then reduce to the winner.
//
// The result is identical to the sequential search in flow.rs: every candidate's cost is
// summed in the same order, and the winner is the lowest cost, earliest in the reference's
// search order (zero, then the window around the guess, then the window around zero).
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

static const int THREADS = 64;
static const int GUESS_SIDE = 2 * SEARCH_RADIUS + 1;      // 9
static const int ZERO_SIDE = 2 * ZERO_SEARCH_RADIUS + 1;  // 17
static const int GUESS_COUNT = GUESS_SIDE * GUESS_SIDE;   // 81
static const int ZERO_COUNT = ZERO_SIDE * ZERO_SIDE;      // 289
static const int CANDIDATES = 1 + GUESS_COUNT + ZERO_COUNT;
// `to` pixels each window needs: the block moved by every candidate, plus one pixel on
// each side for the sub-pixel fit around the winner.
static const int GUESS_TILE = BLOCK + 2 * SEARCH_RADIUS + 2;       // 18
static const int ZERO_TILE = BLOCK + 2 * ZERO_SEARCH_RADIUS + 2;   // 26

groupshared float block_pixels[BLOCK * BLOCK];
groupshared float guess_tile[GUESS_TILE * GUESS_TILE];
groupshared float zero_tile[ZERO_TILE * ZERO_TILE];
groupshared float best_costs[THREADS];
groupshared int best_indices[THREADS];
groupshared float fit_sads[4];

// Top-left `to` pixel of each tile, in plane coordinates.
groupshared int2 guess_origin;
groupshared int2 zero_origin;

float to_pixel(int x, int y)
{
    int2 z = int2(x, y) - zero_origin;
    if (all(z >= 0) && all(z < ZERO_TILE))
        return zero_tile[z.y * ZERO_TILE + z.x];
    int2 g = int2(x, y) - guess_origin;
    if (all(g >= 0) && all(g < GUESS_TILE))
        return guess_tile[g.y * GUESS_TILE + g.x];
    return plane_get(to_plane, width, height, x, y);
}

// Same summation order as flow.rs: rows, then columns.
float block_sad(int x0, int y0, int dx, int dy)
{
    float sum = 0.0;
    for (int y = 0; y < BLOCK; y++)
    {
        for (int x = 0; x < BLOCK; x++)
        {
            sum += abs(block_pixels[y * BLOCK + x] - to_pixel(x0 + x + dx, y0 + y + dy));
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

// Candidate `index` in search order, or false if the reference skips it.
bool candidate(int index, int2 g, out int2 d)
{
    if (index == 0)
    {
        d = int2(0, 0);
        return true;
    }
    if (index <= GUESS_COUNT)
    {
        int k = index - 1;
        d = g + int2(k % GUESS_SIDE, k / GUESS_SIDE) - SEARCH_RADIUS;
        return true;
    }
    int k = index - 1 - GUESS_COUNT;
    d = int2(k % ZERO_SIDE, k / ZERO_SIDE) - ZERO_SEARCH_RADIUS;
    // The window around zero skips what the window around the guess already covered.
    return abs(d.x - g.x) > SEARCH_RADIUS || abs(d.y - g.y) > SEARCH_RADIUS;
}

// Lower cost wins; on equal cost the candidate searched first wins.
bool better(float cost, int index, float other_cost, int other_index)
{
    return cost < other_cost || (cost == other_cost && index < other_index);
}

[numthreads(THREADS, 1, 1)]
void main(uint3 group : SV_GroupID, uint thread : SV_GroupIndex)
{
    int col = (int)group.x;
    int row = (int)group.y;
    // Whole groups are either in range or not, so the early return keeps barriers uniform.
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
    int2 g = int2((int)round_away(guess.x), (int)round_away(guess.y));

    if (thread == 0)
    {
        guess_origin = int2(x0, y0) + g - SEARCH_RADIUS - 1;
        zero_origin = int2(x0, y0) - ZERO_SEARCH_RADIUS - 1;
    }
    GroupMemoryBarrierWithGroupSync();

    block_pixels[thread] = plane_get(from_plane, width, height, x0 + (int)thread % BLOCK, y0 + (int)thread / BLOCK);
    for (int i = (int)thread; i < GUESS_TILE * GUESS_TILE; i += THREADS)
    {
        int2 p = guess_origin + int2(i % GUESS_TILE, i / GUESS_TILE);
        guess_tile[i] = plane_get(to_plane, width, height, p.x, p.y);
    }
    for (int j = (int)thread; j < ZERO_TILE * ZERO_TILE; j += THREADS)
    {
        int2 p = zero_origin + int2(j % ZERO_TILE, j / ZERO_TILE);
        zero_tile[j] = plane_get(to_plane, width, height, p.x, p.y);
    }
    GroupMemoryBarrierWithGroupSync();

    float my_cost = 3.402823466e+38;
    int my_index = CANDIDATES;
    for (int c = (int)thread; c < CANDIDATES; c += THREADS)
    {
        int2 d;
        if (!candidate(c, g, d))
            continue;
        // Zero is costed without a penalty; its distance term is zero anyway.
        int moved = min(abs(d.x - g.x) + abs(d.y - g.y), abs(d.x) + abs(d.y));
        float cost = c == 0 ? block_sad(x0, y0, 0, 0) : block_sad(x0, y0, d.x, d.y) + SMOOTHNESS * BLOCK * moved;
        if (better(cost, c, my_cost, my_index))
        {
            my_cost = cost;
            my_index = c;
        }
    }
    best_costs[thread] = my_cost;
    best_indices[thread] = my_index;
    GroupMemoryBarrierWithGroupSync();
    for (uint stride = THREADS / 2; stride > 0; stride /= 2)
    {
        if (thread < stride && better(best_costs[thread + stride], best_indices[thread + stride], best_costs[thread], best_indices[thread]))
        {
            best_costs[thread] = best_costs[thread + stride];
            best_indices[thread] = best_indices[thread + stride];
        }
        GroupMemoryBarrierWithGroupSync();
    }

    int2 best;
    candidate(best_indices[0], g, best);
    // Four threads fit the sub-pixel parabolas: left, right, up, down of the winner.
    if (thread < 4)
    {
        int2 step = thread == 0 ? int2(-1, 0) : thread == 1 ? int2(1, 0) : thread == 2 ? int2(0, -1) : int2(0, 1);
        fit_sads[thread] = block_sad(x0, y0, best.x + step.x, best.y + step.y);
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread == 0)
    {
        float centre = block_sad(x0, y0, best.x, best.y);
        float2 vector_out = float2(best);
        if (subpixel != 0 && centre > 0.0)
        {
            vector_out.x += parabola(fit_sads[0], centre, fit_sads[1]);
            vector_out.y += parabola(fit_sads[2], centre, fit_sads[3]);
        }
        flow[row * cols + col] = vector_out;
    }
}
