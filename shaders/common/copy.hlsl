// u0[i] = t0[i] for i < count. Used to test that inputs and buffers bind correctly.
cbuffer Params : register(b0)
{
    uint count;
};

ByteAddressBuffer source : register(t0);
RWByteAddressBuffer destination : register(u0);

[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (id.x < count)
        destination.Store(id.x * 4, source.Load(id.x * 4));
}
