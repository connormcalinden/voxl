// YUV planes from the decoder. Coordinates run top to bottom in the GDK texture.
in vec2 uv;
out vec4 colour;
uniform sampler2D luma, chroma, vPlane;
uniform bool nv12, fullRange, bt709, sharpen;
uniform float spread;

vec2 sampleChroma(vec2 p) {
    vec2 c = texture(chroma, p).rg;
    if (!nv12) c.y = texture(vPlane, p).r;
    return c;
}

void main() {
    vec2 texels = vec2(textureSize(luma, 0));
    float y;
    vec2 c;
    if (sharpen) {
        // Steepen interpolation without moving pixel centres. Limit halos around text,
        // and fade out the correction at stripe boundaries as in StreamRenderer.swift.
        vec2 p = uv * texels - 0.5;
        vec2 f = fract(p);
        vec2 coord = (floor(p) + mix(f, smoothstep(0.0, 1.0, f), 0.65) + 0.5) / texels;
        vec2 dx = vec2(1.0 / texels.x, 0.0), dy = vec2(0.0, 1.0 / texels.y);
        y = texture(luma, coord).r;
        float around = texture(luma, coord-dx).r + texture(luma, coord+dx).r
                     + texture(luma, coord-dy).r + texture(luma, coord+dy).r;
        float edge = min(uv.y, 1.0 - uv.y) * texels.y;
        y += smoothstep(0.5, 1.5, edge) * clamp((y - 0.25*around)*0.72, -0.045, 0.045);
        c = sampleChroma(uv);
    } else if (spread > 0.0) {
        y = 0.0;
        c = vec2(0.0);
        for (int i = 0; i < 4; ++i) {
            vec2 p = uv + spread / texels * vec2((i & 1) == 0 ? -1 : 1, (i & 2) == 0 ? -1 : 1);
            y += texture(luma, p).r * 0.25;
            c += sampleChroma(p) * 0.25;
        }
    } else {
        y = texture(luma, uv).r;
        c = sampleChroma(uv);
    }
    if (!fullRange) y = (y * 255.0 - 16.0) / 219.0;
    c = (c * 255.0 - 128.0) / (fullRange ? 255.0 : 224.0);
    vec3 rgb = bt709
        ? vec3(y + 1.5748*c.y, y - 0.187324*c.x - 0.468124*c.y, y + 1.8556*c.x)
        : vec3(y + 1.402*c.y, y - 0.344136*c.x - 0.714136*c.y, y + 1.772*c.x);
    colour = vec4(clamp(rgb, 0.0, 1.0), 1.0);
}
