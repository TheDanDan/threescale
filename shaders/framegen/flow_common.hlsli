// Shared helpers for the block-matching optical flow kernels. They mirror
// engine/src/framegen/flow.rs line for line; that file is the reference.

static const int BLOCK = 8;
static const int SEARCH_RADIUS = 4;
static const int ZERO_SEARCH_RADIUS = 8;
static const float SMOOTHNESS = 0.5;
static const float MEDIAN_TOLERANCE = 1.1;

// Rust's f32::round: halves away from zero. HLSL round() may round halves to even.
float round_away(float x)
{
    return sign(x) * floor(abs(x) + 0.5);
}

float plane_get(RWStructuredBuffer<float> plane, int width, int height, int x, int y)
{
    x = clamp(x, 0, width - 1);
    y = clamp(y, 0, height - 1);
    return plane[y * width + x];
}

float plane_sample(RWStructuredBuffer<float> plane, int width, int height, float x, float y)
{
    float fx = floor(x);
    float fy = floor(y);
    float wx = x - fx;
    float wy = y - fy;
    int x0 = (int)fx;
    int y0 = (int)fy;
    float top = plane_get(plane, width, height, x0, y0) * (1.0 - wx) + plane_get(plane, width, height, x0 + 1, y0) * wx;
    float bottom = plane_get(plane, width, height, x0, y0 + 1) * (1.0 - wx) + plane_get(plane, width, height, x0 + 1, y0 + 1) * wx;
    return top * (1.0 - wy) + bottom * wy;
}

float2 field_at(RWStructuredBuffer<float2> field, int cols, int rows, int col, int row)
{
    col = clamp(col, 0, cols - 1);
    row = clamp(row, 0, rows - 1);
    return field[row * cols + col];
}

// Bilinear sample at pixel position (x, y), with block centres as the samples.
float2 field_sample(RWStructuredBuffer<float2> field, int cols, int rows, float x, float y)
{
    float fx = x / BLOCK - 0.5;
    float fy = y / BLOCK - 0.5;
    float c0f = floor(fx);
    float r0f = floor(fy);
    float wx = fx - c0f;
    float wy = fy - r0f;
    int c0 = (int)c0f;
    int r0 = (int)r0f;
    float2 top = lerp(field_at(field, cols, rows, c0, r0), field_at(field, cols, rows, c0 + 1, r0), wx);
    float2 bottom = lerp(field_at(field, cols, rows, c0, r0 + 1), field_at(field, cols, rows, c0 + 1, r0 + 1), wx);
    return lerp(top, bottom, wy);
}
