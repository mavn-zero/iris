#version 300 es
precision highp float;

uniform sampler2D u_screen;
uniform vec2 u_res;      // surface size (physical px)
uniform vec2 u_tex_size; // captured frame size (physical px)
uniform vec2 u_cursor;   // lens center (physical px, top-left origin)
uniform vec2 u_vel;      // smoothed lens velocity (px/s)
uniform float u_radius;  // animated lens radius (physical px)
uniform float u_zoom;    // animated zoom factor (>= 1.0)
uniform float u_open;    // open progress (0.0..1.0)
uniform float u_glass;   // 0.0 = flat optics, 1.0 = glass bevel
uniform float u_dim;     // background dim factor
uniform float u_flip_y;  // 1.0 when screencopy Y_INVERT is set
uniform float u_pick;    // 1.0 draws the pick reticle & color rim (--pick mode)

out vec4 frag_color;

vec2 to_tex_uv(vec2 uv) {
    uv = clamp(uv, vec2(0.0), vec2(1.0));
    return vec2(uv.x, mix(uv.y, 1.0 - uv.y, u_flip_y));
}

// Exact unfiltered source pixel under the lens center, matching app.rs::pick_color.
vec3 sample_picked_color() {
    vec2 uv = clamp(u_cursor / u_res, vec2(0.0), vec2(1.0));
    ivec2 tex_size = textureSize(u_screen, 0);
    ivec2 tc = clamp(ivec2(floor(uv * vec2(tex_size))), ivec2(0), tex_size - ivec2(1));
    if (u_flip_y > 0.5) {
        tc.y = (tex_size.y - 1) - tc.y;
    }
    return texelFetch(u_screen, tc, 0).rgb;
}

// 5-tap Catmull-Rom bicubic filter using hardware bilinear taps.
vec3 sample_catmull_rom(vec2 uv) {
    vec2 pos = uv * u_tex_size;
    vec2 tc1 = floor(pos - 0.5) + 0.5;
    vec2 f = pos - tc1;
    vec2 f2 = f * f;
    vec2 f3 = f2 * f;

    vec2 w0 = f2 - 0.5 * (f3 + f);
    vec2 w1 = 1.5 * f3 - 2.5 * f2 + 1.0;
    vec2 w3 = 0.5 * (f3 - f2);
    vec2 w2 = 1.0 - w0 - w1 - w3;

    vec2 w12 = w1 + w2;
    vec2 off12 = w2 / max(w12, vec2(1e-5));

    vec2 inv = 1.0 / u_tex_size;
    vec2 tc0  = (tc1 - 1.0) * inv;
    vec2 tc3  = (tc1 + 2.0) * inv;
    vec2 tc12 = (tc1 + off12) * inv;

    vec3 acc = vec3(0.0);
    acc += texture(u_screen, vec2(tc12.x, tc0.y)).rgb  * (w12.x * w0.y);
    acc += texture(u_screen, vec2(tc0.x,  tc12.y)).rgb * (w0.x  * w12.y);
    acc += texture(u_screen, vec2(tc12.x, tc12.y)).rgb * (w12.x * w12.y);
    acc += texture(u_screen, vec2(tc3.x,  tc12.y)).rgb * (w3.x  * w12.y);
    acc += texture(u_screen, vec2(tc12.x, tc3.y)).rgb  * (w12.x * w3.y);

    float wsum = w12.x * w0.y + w0.x * w12.y + w12.x * w12.y + w3.x * w12.y + w12.x * w3.y;
    return clamp(acc / max(wsum, 1e-5), 0.0, 1.0);
}

// Contrast Adaptive Sharpening blended onto Catmull-Rom.
vec3 sample_crisp(vec2 uv) {
    vec2 tuv = to_tex_uv(uv);
    vec3 c = sample_catmull_rom(tuv);

    vec2 px = 1.0 / u_tex_size;
    vec3 n = texture(u_screen, clamp(tuv + vec2(0.0, -px.y), 0.0, 1.0)).rgb;
    vec3 s = texture(u_screen, clamp(tuv + vec2(0.0,  px.y), 0.0, 1.0)).rgb;
    vec3 e = texture(u_screen, clamp(tuv + vec2( px.x, 0.0), 0.0, 1.0)).rgb;
    vec3 w = texture(u_screen, clamp(tuv + vec2(-px.x, 0.0), 0.0, 1.0)).rgb;

    vec3 mn = min(c, min(min(n, s), min(e, w)));
    vec3 mx = max(c, max(max(n, s), max(e, w)));
    vec3 amp = sqrt(clamp(min(mn, 1.0 - mx) / max(mx, vec3(1e-4)), 0.0, 1.0));

    float peak = -1.0 / mix(8.0, 5.0, 0.28);
    vec3 wt = amp * peak;
    vec3 cas = clamp((c + (n + s + e + w) * wt) / (1.0 + 4.0 * wt), 0.0, 1.0);
    return mix(c, cas, 0.42);
}

void main() {
    vec2 px = vec2(gl_FragCoord.x, u_res.y - gl_FragCoord.y);
    vec3 bg = texture(u_screen, to_tex_uv(px / u_res)).rgb;

    if (u_radius < 0.75) {
        frag_color = vec4(bg, 1.0);
        return;
    }

    vec3 out_col = bg * (1.0 - u_dim * u_open);

    // Slight stretch along velocity vector.
    vec2 delta = px - u_cursor;
    float speed = length(u_vel);
    vec2 warped = delta;
    if (speed > 2.0 && u_glass > 0.01) {
        vec2 dir = u_vel / speed;
        float stretch = 1.0 + clamp(speed * 0.000038, 0.0, 0.055) * u_glass;
        float along = dot(delta, dir);
        vec2 perp = delta - dir * along;
        warped = dir * (along / stretch) + perp * sqrt(stretch);
    }

    float dist = length(warped);
    float r = dist / u_radius;
    float aa = max(fwidth(dist), 1.0);
    float rim_pad = u_pick > 0.5 ? 2.0 : 0.0;

    // Contact shadow offset slightly below the lens.
    float shadow_r = u_radius + (u_pick > 0.5 ? 1.2 : 0.0);
    float shadow_d = length(px - (u_cursor + vec2(0.0, 4.5))) - shadow_r;
    float shadow = exp(-max(shadow_d, 0.0) / 10.0) * 0.28 * u_open;
    out_col *= (1.0 - shadow);

    if (dist > u_radius + rim_pad + aa) {
        frag_color = vec4(out_col, 1.0);
        return;
    }

    vec2 nrm = dist > 0.001 ? warped / dist : vec2(0.0, -1.0);
    vec2 key_dir = normalize(vec2(-0.62, -0.78));
    float spec_top = pow(max(dot(nrm, key_dir), 0.0), 6.0);
    float spec_bot = pow(max(dot(nrm, -key_dir), 0.0), 8.0);

    float mask = 1.0 - smoothstep(u_radius - aa, u_radius + aa, dist);
    vec3 final_col = out_col;

    if (mask > 0.001) {
        // Monotonic convex bevel on the outer 18%.
        float edge_t = clamp((r - 0.82) / 0.18, 0.0, 1.0);
        float curve = edge_t * edge_t * (3.0 - 2.0 * edge_t);
        float nz = sqrt(max(1.0 - edge_t * edge_t, 0.001));

        vec2 zoomed_off = delta / u_zoom;
        float bevel_pull = 1.0 + 0.24 * curve * curve * u_glass;
        vec2 sample_off = zoomed_off * bevel_pull;

        // Zoom-invariant radial chromatic dispersion on the outer bevel.
        float disp = 2.0 * curve * curve * u_glass / u_zoom;
        vec2 uv_c = (u_cursor + sample_off) / u_res;
        vec3 lens_col;
        if (disp > 0.12) {
            vec2 uv_r = (u_cursor + sample_off + nrm * disp) / u_res;
            vec2 uv_b = (u_cursor + sample_off - nrm * disp) / u_res;
            lens_col.r = sample_crisp(uv_r).r;
            lens_col.g = sample_crisp(uv_c).g;
            lens_col.b = sample_crisp(uv_b).b;
        } else {
            lens_col = sample_crisp(uv_c);
        }

        // Fresnel rim and specular highlight arcs.
        float fresnel = pow(1.0 - nz, 3.0) * u_glass;
        float glass_lip = smoothstep(0.93, 0.995, r) * u_glass;
        lens_col *= (1.0 - glass_lip * 0.14);

        float thin_rim = smoothstep(u_radius - 1.5, u_radius - 0.25, dist) * mask;
        lens_col += vec3(0.90, 0.95, 1.0) * fresnel * (0.04 + 0.16 * spec_top + 0.07 * spec_bot);
        lens_col += vec3(0.96, 0.99, 1.0) * thin_rim * mix(
            0.22,
            0.14 + 0.62 * spec_top + 0.22 * spec_bot,
            u_glass
        );

        final_col = mix(out_col, clamp(lens_col, 0.0, 1.0), mask);
    }

    if (u_pick > 0.5) {
        float open_a = clamp(u_open, 0.0, 1.0);

        // Sleek 2.25px live-color rim with a fine 0.9px luma-adaptive outer hairline.
        float sd = dist - u_radius;
        float rim_aa = max(aa * 0.65, 0.65);
        float color_band = smoothstep(-1.75 - rim_aa, -1.75 + rim_aa, sd)
                         * (1.0 - smoothstep(0.5 - rim_aa, 0.5 + rim_aa, sd));
        float hairline_band = smoothstep(0.5 - rim_aa, 0.5 + rim_aa, sd)
                            * (1.0 - smoothstep(1.4 - rim_aa, 1.4 + rim_aa, sd));

        if (color_band + hairline_band > 0.001) {
            vec3 picked = sample_picked_color();
            float luma = dot(picked, vec3(0.2126, 0.7152, 0.0722));
            vec3 hairline = (luma > 0.55) ? vec3(0.06) : vec3(0.92);
            vec3 glass_ring = clamp(picked + vec3(1.0) * spec_top * 0.20 * u_glass, 0.0, 1.0);

            final_col = mix(final_col, hairline, hairline_band * 0.75 * open_a);
            final_col = mix(final_col, glass_ring, color_band * open_a);
        }

        // Center pixel reticle.
        if (mask > 0.001) {
            float half_px = max(3.0, 0.5 * u_zoom * (u_res.x / u_tex_size.x));
            float cdist = length(delta);
            float ring = abs(cdist - (half_px + 1.5));
            float outer = 1.0 - smoothstep(1.4, 2.2, ring);
            float inner = 1.0 - smoothstep(0.5, 1.1, ring);
            vec3 ring_col = mix(vec3(0.0), vec3(1.0), inner);
            final_col = mix(final_col, ring_col, outer * 0.9 * open_a);
        }
    }

    frag_color = vec4(final_col, 1.0);
}
