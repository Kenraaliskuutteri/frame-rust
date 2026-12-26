struct MusicUniforms {
    custom: vec4<f32>, // enabled, blur radius, brightness, opacity
    res_time_fade: vec4<f32>,   // vw, vh, time_sec, bg_fade
    art_rect: vec4<f32>,        // x, y, size, radius
    prog_rect: vec4<f32>,       // x, y, width, height
    ctrl_rect: vec4<f32>,       // center_x, center_y, radius, spacing
    viz_rect: vec4<f32>,        // x, y, width, height
    flags_a: vec4<f32>,         // backdrop_mode, viz_enabled, viz_style, show_art
    flags_b: vec4<f32>,         // show_progress, progress_01, has_art_curr, has_art_prev
    flags_c: vec4<f32>,         // art_fade, motion_active, art_aspect_curr, art_aspect_prev
    flags_d: vec4<f32>,         // play_ease, sub_bass, show_controls, hovered_btn (-1,0,1,2)
    color_base: vec4<f32>,      // rgb, avg_luminance
    color_mid: vec4<f32>,       // rgb, has_track
    color_accent: vec4<f32>,    // rgb, is_playing_raw
    color_highlight: vec4<f32>, // rgb, 0
    spectrum_l: array<vec4<f32>, 16>,
    spectrum_r: array<vec4<f32>, 16>,
    peaks: array<vec4<f32>, 16>,
};

@group(0) @binding(8) var t_custom: texture_2d<f32>;
@group(0) @binding(0) var<uniform> u: MusicUniforms;
@group(0) @binding(1) var t_bg_prev: texture_2d<f32>;
@group(0) @binding(2) var t_bg_curr: texture_2d<f32>;
@group(0) @binding(3) var t_art_prev: texture_2d<f32>;
@group(0) @binding(4) var t_art_curr: texture_2d<f32>;
@group(0) @binding(5) var t_grain: texture_2d<f32>;
@group(0) @binding(6) var s_lin: sampler;
@group(0) @binding(7) var s_grain: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 3.0,  1.0),
    );
    let p = positions[idx];
    var out: VsOut;
    out.pos = vec4<f32>(p, 0.0, 1.0);
    out.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    return out;
}

fn sd_round_box(p: vec2<f32>, half_sz: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - half_sz + vec2<f32>(r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

fn sd_triangle(p: vec2<f32>, p0: vec2<f32>, p1: vec2<f32>, p2: vec2<f32>) -> f32 {
    let e0 = p1 - p0;
    let e1 = p2 - p1;
    let e2 = p0 - p2;
    let v0 = p - p0;
    let v1 = p - p1;
    let v2 = p - p2;
    let pq0 = v0 - e0 * clamp(dot(v0, e0) / max(dot(e0, e0), 1e-5), 0.0, 1.0);
    let pq1 = v1 - e1 * clamp(dot(v1, e1) / max(dot(e1, e1), 1e-5), 0.0, 1.0);
    let pq2 = v2 - e2 * clamp(dot(v2, e2) / max(dot(e2, e2), 1e-5), 0.0, 1.0);
    let s = sign(e0.x * e2.y - e0.y * e2.x);
    let d0 = vec2<f32>(dot(pq0, pq0), s * (v0.x * e0.y - v0.y * e0.x));
    let d1 = vec2<f32>(dot(pq1, pq1), s * (v1.x * e1.y - v1.y * e1.x));
    let d2 = vec2<f32>(dot(pq2, pq2), s * (v2.x * e2.y - v2.y * e2.x));
    let d = min(min(d0, d1), d2);
    return -sqrt(d.x) * sign(d.y);
}

fn cover_uv(uv: vec2<f32>, view_aspect: f32, img_aspect: f32) -> vec2<f32> {
    var out = uv - vec2<f32>(0.5);
    if (view_aspect > img_aspect) {
        out.y *= img_aspect / max(view_aspect, 0.01);
    } else {
        out.x *= view_aspect / max(img_aspect, 0.01);
    }
    return clamp(out + vec2<f32>(0.5), vec2<f32>(0.0), vec2<f32>(1.0));
}

fn packed_band(arr: array<vec4<f32>, 16>, idx: i32) -> f32 {
    let c = u32(clamp(idx, 0, 63));
    let v = arr[c >> 2u];
    let lane = c & 3u;
    if (lane == 0u) { return v.x; }
    if (lane == 1u) { return v.y; }
    if (lane == 2u) { return v.z; }
    return v.w;
}

fn sample_arr(arr: array<vec4<f32>, 16>, t: f32, max_bin: f32) -> f32 {
    let f = clamp(t, 0.0, 1.0) * max_bin;
    let i0 = i32(floor(f));
    return mix(packed_band(arr, i0), packed_band(arr, i0 + 1), fract(f));
}

fn boost_saturation(c: vec3<f32>, amount: f32) -> vec3<f32> {
    let l = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    return clamp(mix(vec3<f32>(l), c, amount), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn draw_liquid_mesh(uv: vec2<f32>, time_sec: f32, base: vec3<f32>, mid: vec3<f32>, acc: vec3<f32>, hi: vec3<f32>, motion: f32) -> vec3<f32> {
    let t = time_sec * motion;
    let p1 = vec2<f32>(0.24 + 0.12 * sin(t * 0.13), 0.36 + 0.10 * cos(t * 0.11));
    let p2 = vec2<f32>(0.78 + 0.11 * cos(t * 0.10), 0.64 + 0.12 * sin(t * 0.09));
    let p3 = vec2<f32>(0.50 + 0.16 * sin(t * 0.07 + 1.8), 0.86 + 0.08 * cos(t * 0.12));
    let p4 = vec2<f32>(0.68 + 0.12 * cos(t * 0.08 + 0.9), 0.22 + 0.10 * sin(t * 0.14));

    let g1 = exp(-dot(uv - p1, uv - p1) * 2.5);
    let g2 = exp(-dot(uv - p2, uv - p2) * 2.3);
    let g3 = exp(-dot(uv - p3, uv - p3) * 3.0);
    let g4 = exp(-dot(uv - p4, uv - p4) * 3.4);

    // Rich contrasting dual-tone mesh so dark moody covers still show lush color separation.
    let cool_comp = vec3<f32>(mid.z, mid.x * 0.55 + mid.y * 0.45, mid.y * 0.7 + mid.x * 0.3) * 0.95;
    var mesh = base * 0.88;
    mesh = mix(mesh, cool_comp, clamp(g2 * 0.72 + g3 * 0.36, 0.0, 1.0));
    mesh += acc * g1 * 0.56;
    mesh += hi * g4 * 0.28;
    return boost_saturation(mesh, 1.18);
}

fn draw_placeholder_art(local_uv: vec2<f32>, time_sec: f32, play_ease: f32, acc: vec3<f32>, mid: vec3<f32>) -> vec3<f32> {
    let c = (local_uv - vec2<f32>(0.5)) * 2.0;
    let d = length(c);
    var col = mix(vec3<f32>(0.07, 0.08, 0.12), mid * 0.65, clamp(1.0 - d * 0.82, 0.0, 1.0));
    let disc = smoothstep(0.70, 0.68, d);
    let ang = atan2(c.y, c.x) + time_sec * 0.48 * play_ease;
    let sheen = 0.065 * pow(max(0.0, cos(ang * 2.0)), 6.0);
    let grooves = 0.032 * sin(d * 60.0) + sheen;
    let vinyl = vec3<f32>(0.065, 0.07, 0.09) + vec3<f32>(grooves);
    col = mix(col, vinyl, disc * 0.94);
    let label_mask = smoothstep(0.25, 0.23, d);
    col = mix(col, mix(acc, u.color_highlight.rgb, local_uv.y) * 0.86, label_mask);
    col = mix(col, vec3<f32>(0.06, 0.07, 0.10), smoothstep(0.055, 0.042, d));
    return col;
}

fn draw_control_button(
    px: vec2<f32>,
    center: vec2<f32>,
    radius: f32,
    kind: i32,
    is_hovered: f32,
    is_playing: f32,
    acc: vec3<f32>,
) -> vec4<f32> {
    let p = px - center;
    let d = length(p);
    if (d > radius + 14.0) {
        return vec4<f32>(0.0);
    }

    var out_col = vec3<f32>(0.0);
    var out_a = 0.0;

    // Soft ambient glow on hover (pure SDF, zero shadowBlur).
    if (is_hovered > 0.5) {
        let glow = exp(-max(d - radius, 0.0) * 0.18) * 0.34;
        out_col = acc;
        out_a = glow;
    }

    // Minimal Teenage Engineering-inspired translucent circular cap.
    let fill_a = select(0.11, 0.24, kind == 1) + is_hovered * 0.16;
    let fill_rgb = vec3<f32>(1.0);
    let circle_mask = smoothstep(radius + 0.9, radius - 0.7, d);
    out_col = mix(out_col, fill_rgb, circle_mask * fill_a);
    out_a = max(out_a, circle_mask * fill_a);

    // Crisp 1px specular border ring.
    let ring = smoothstep(1.3, 0.0, abs(d - radius)) * (select(0.28, 0.46, kind == 1) + is_hovered * 0.42);
    out_col = mix(out_col, vec3<f32>(1.0), ring);
    out_a = max(out_a, ring);

    // Crisp vector icon glyphs.
    let s = radius * 0.42;
    var g_dist = 999.0;
    if (kind == 0) {
        // Previous: vertical bar + left-pointing triangle.
        let bar = sd_round_box(p - vec2<f32>(-s * 0.62, 0.0), vec2<f32>(s * 0.14, s * 0.68), s * 0.06);
        let tri = sd_triangle(p, vec2<f32>(-s * 0.42, 0.0), vec2<f32>(s * 0.64, -s * 0.66), vec2<f32>(s * 0.64, s * 0.66));
        g_dist = min(bar, tri);
    } else if (kind == 1) {
        // Play / Pause morph.
        if (is_playing > 0.5) {
            let b1 = sd_round_box(p - vec2<f32>(-s * 0.36, 0.0), vec2<f32>(s * 0.20, s * 0.72), s * 0.09);
            let b2 = sd_round_box(p - vec2<f32>(s * 0.36, 0.0), vec2<f32>(s * 0.20, s * 0.72), s * 0.09);
            g_dist = min(b1, b2);
        } else {
            g_dist = sd_triangle(p, vec2<f32>(s * 0.76, 0.0), vec2<f32>(-s * 0.46, -s * 0.72), vec2<f32>(-s * 0.46, s * 0.72));
        }
    } else {
        // Next: right-pointing triangle + vertical bar.
        let tri = sd_triangle(p, vec2<f32>(s * 0.42, 0.0), vec2<f32>(-s * 0.64, -s * 0.66), vec2<f32>(-s * 0.64, s * 0.66));
        let bar = sd_round_box(p - vec2<f32>(s * 0.62, 0.0), vec2<f32>(s * 0.14, s * 0.68), s * 0.06);
        g_dist = min(bar, tri);
    }
    let glyph_mask = smoothstep(0.95, -0.55, g_dist) * (0.86 + is_hovered * 0.14);
    out_col = mix(out_col, vec3<f32>(1.0), glyph_mask);
    out_a = max(out_a, glyph_mask);

    return vec4<f32>(out_col, clamp(out_a, 0.0, 1.0));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let res = u.res_time_fade.xy;
    let time_sec = u.res_time_fade.z;
    let bg_fade = u.res_time_fade.w;
    let px = in.uv * res;
    let view_aspect = res.x / max(res.y, 1.0);

    let backdrop_mode = u.flags_a.x;
    let viz_enabled = u.flags_a.y > 0.5;
    let viz_style = u.flags_a.z;
    let show_art = u.flags_a.w > 0.5;
    let show_prog = u.flags_b.x > 0.5;
    let prog_val = u.flags_b.y;
    let has_art_curr = u.flags_b.z > 0.5;
    let has_art_prev = u.flags_b.w > 0.5;
    let art_fade = u.flags_c.x;
    let motion_active = u.flags_c.y;
    let art_aspect_curr = u.flags_c.z;
    let art_aspect_prev = u.flags_c.w;
    let play_ease = u.flags_d.x;
    let sub_bass = u.flags_d.y;
    let show_controls = u.flags_d.z > 0.5;
    let hovered_btn = u.flags_d.w;

    let base_c = u.color_base.rgb;
    let avg_lum = u.color_base.w;
    let mid_c = u.color_mid.rgb;
    let acc_c = u.color_accent.rgb;
    let hi_c = u.color_highlight.rgb;
    let is_playing_raw = u.color_accent.w;

    // 1. Living Spatial Cover-Art Spread Backdrop (preserves top/bottom/side album hues!)
    var col = draw_liquid_mesh(in.uv, time_sec, base_c, mid_c, acc_c, hi_c, motion_active);
    if (backdrop_mode < 0.5) {
        let zoom = 0.88 - 0.02 * sin(time_sec * 0.14) * motion_active;
        let bg_uv_base = (in.uv - vec2<f32>(0.5)) * zoom + vec2<f32>(0.5);
        let b_prev = select(col, textureSample(t_bg_prev, s_lin, cover_uv(bg_uv_base, view_aspect, art_aspect_prev)).rgb, has_art_prev);
        let b_curr = select(col, textureSample(t_bg_curr, s_lin, cover_uv(bg_uv_base, view_aspect, art_aspect_curr)).rgb, has_art_curr);
        let art_spread = boost_saturation(mix(b_prev, b_curr, bg_fade), 1.42);
        // Keep the actual spatial cover colors dominant instead of muddying into one tone.
        col = mix(col, art_spread, 0.84);

        // Directional spatial glow bleeding directly outward from the cover edges
        // (e.g. purple/blue top bleeds upward, fiery orange bottom bleeds downward).
        if (u.art_rect.z > 8.0) {
            let art_c = u.art_rect.xy + vec2<f32>(u.art_rect.z * 0.5);
            let rel_px = (px - art_c) / max(u.art_rect.z * 1.15, 1.0);
            let bleed_uv = clamp(rel_px * 0.44 + vec2<f32>(0.5), vec2<f32>(0.05), vec2<f32>(0.95));
            let e_prev = select(col, textureSample(t_bg_prev, s_lin, bleed_uv).rgb, has_art_prev);
            let e_curr = select(col, textureSample(t_bg_curr, s_lin, bleed_uv).rgb, has_art_curr);
            let edge_col = boost_saturation(mix(e_prev, e_curr, bg_fade), 1.50);
            let d_spread = length((in.uv - art_c / max(res, vec2<f32>(1.0))) * vec2<f32>(view_aspect, 1.0));
            let spread_mask = exp(-d_spread * d_spread * 2.2);
            col += edge_col * spread_mask * (0.28 + 0.08 * sub_bass * play_ease);
        }
    } else if (backdrop_mode >= 1.5) {
        let halo_c = vec2<f32>(0.34, 0.45);
        let d_h = length((in.uv - halo_c) * vec2<f32>(view_aspect, 1.0));
        col = vec3<f32>(0.028, 0.032, 0.044) + acc_c * exp(-d_h * d_h * 3.4) * 0.18;
    }

    // Velvety dark scrim that keeps distinct cover hues vivid while preserving crisp white text.
    if (backdrop_mode < 1.5) {
        let bg_lum = dot(col, vec3<f32>(0.2126, 0.7152, 0.0722));
        let adaptive_scrim = smoothstep(0.28, 0.80, max(avg_lum, bg_lum)) * 0.44;
        let vign = smoothstep(1.38, 0.16, length((in.uv - vec2<f32>(0.5)) * vec2<f32>(1.06, 0.96)));
        col = col * (0.28 + 0.46 * vign) * (1.0 - adaptive_scrim);
        // Very subtle readability tint behind the text/controls column without flattening hues.
        let band_y = (in.uv.y - 0.48) / 0.34;
        let stage_band = exp(-(band_y * band_y));
        col *= 1.0 - 0.14 * stage_band;
        col = max(col, vec3<f32>(0.020, 0.022, 0.032));
    }

    if (u.custom.x > 0.5) {
        let size = vec2<f32>(textureDimensions(t_custom, 0));
        let uv = cover_uv(in.uv, view_aspect, size.x / size.y);
        var bg = textureSampleLevel(t_custom, s_lin, uv, 0.0);
        if (u.custom.y > 0.0) {
            // A normalized 3x3 tent filter. Skip the extra taps at zero blur.
            let step_uv = u.custom.y / size;
            bg *= 4.0;
            for (var i = -1; i <= 1; i++) {
                for (var j = -1; j <= 1; j++) {
                    if (i == 0 && j == 0) { continue; }
                    let offset = vec2<f32>(f32(i), f32(j)) * step_uv;
                    let weight = select(1.0, 2.0, i == 0 || j == 0);
                    bg += weight * textureSampleLevel(t_custom, s_lin, uv + offset, 0.0);
                }
            }
            bg /= 16.0;
        }
        col = mix(col, bg.rgb * u.custom.z, bg.a * u.custom.w);
    }

    // Subtle tileable 128x128 monochrome film grain (~2.2% opacity) eliminates 8-bit banding.
    let grain_uv = px / 128.0;
    let grain = textureSample(t_grain, s_grain, grain_uv).r - 0.5;
    col += vec3<f32>(grain * 0.022);

    // 2. Album Art Card (ambient halo + sub-bass micro-pulse + 1.04->1.00 settle + specular rim)
    if (show_art && u.art_rect.z > 8.0) {
        let settle = 1.0 + (1.0 - art_fade) * 0.04;
        let pulse = 1.0 + sub_bass * 0.015 * play_ease;
        let sz = u.art_rect.z * settle * pulse;
        let base_sz = u.art_rect.z;
        let rad = u.art_rect.w * (sz / max(base_sz, 1.0));
        let center = u.art_rect.xy + vec2<f32>(base_sz * 0.5);
        let half_sz = vec2<f32>(sz * 0.5);

        // Soft colored ambient halo modulated gently by sub-bass energy (never animates box-shadow).
        let d_halo = sd_round_box(px - center, half_sz, rad);
        let halo_a = (0.20 + sub_bass * 0.10 * play_ease) * (0.65 + 0.35 * play_ease);
        let halo_glow = exp(-max(d_halo, 0.0) / max(sz * 0.28, 1.0)) * halo_a;
        col += acc_c * halo_glow;

        // Tight physical contact shadow underneath the cover.
        let d_shadow = sd_round_box(px - (center + vec2<f32>(0.0, sz * 0.048)), half_sz, rad);
        col *= 1.0 - smoothstep(sz * 0.11, -2.0, d_shadow) * 0.58;

        if (d_halo < 2.0) {
            let local_uv = clamp((px - (center - half_sz)) / sz, vec2<f32>(0.0), vec2<f32>(1.0));
            let a_prev = select(draw_placeholder_art(local_uv, time_sec, play_ease, acc_c, mid_c), textureSampleLevel(t_art_prev, s_lin, cover_uv(local_uv, 1.0, art_aspect_prev), 0.0).rgb, has_art_prev);
            let a_curr = select(draw_placeholder_art(local_uv, time_sec, play_ease, acc_c, mid_c), textureSampleLevel(t_art_curr, s_lin, cover_uv(local_uv, 1.0, art_aspect_curr), 0.0).rgb, has_art_curr);
            var card = mix(a_prev, a_curr, art_fade);
            // Gently settle/dim artwork slightly while paused.
            card *= 0.88 + 0.12 * play_ease;
            // Crisp 1px directional inner specular rim (brighter top-left, fading bottom-right).
            let rim_band = smoothstep(1.5, 0.0, abs(d_halo + 0.6));
            let dir_grad = clamp(1.15 - (local_uv.x * 0.55 + local_uv.y * 0.55), 0.12, 1.0);
            card = mix(card, vec3<f32>(1.0), rim_band * dir_grad * 0.42);
            col = mix(col, card, smoothstep(1.0, -0.7, d_halo));
        }
    }

    // 3. Progress Bar (frosted rail + crisp pearlescent accent fill + luminous playhead dot)
    if (show_prog && u.prog_rect.z > 20.0) {
        let ph = u.prog_rect.w;
        let pw = u.prog_rect.z;
        let pc = u.prog_rect.xy + vec2<f32>(pw * 0.5, ph * 0.5);
        let d_track = sd_round_box(px - pc, vec2<f32>(pw * 0.5, ph * 0.5), ph * 0.5);
        col = mix(col, vec3<f32>(1.0), smoothstep(0.8, -0.6, d_track) * 0.22);

        let fill_w = max(ph, pw * prog_val);
        let fc = u.prog_rect.xy + vec2<f32>(fill_w * 0.5, ph * 0.5);
        let d_fill = sd_round_box(px - fc, vec2<f32>(fill_w * 0.5, ph * 0.5), ph * 0.5);
        let prog_t = clamp((px.x - u.prog_rect.x) / max(fill_w, 1.0), 0.0, 1.0);
        let pearl_start = mix(vec3<f32>(0.88, 0.90, 0.95), acc_c, 0.30);
        let fill_col = mix(pearl_start, vec3<f32>(0.98, 0.99, 1.0), prog_t);
        col = mix(col, fill_col, smoothstep(0.8, -0.6, d_fill) * (0.78 + 0.20 * play_ease));

        let knob_p = u.prog_rect.xy + vec2<f32>(clamp(pw * prog_val, ph * 0.5, pw - ph * 0.5), ph * 0.5);
        let d_knob = length(px - knob_p);
        col += vec3<f32>(0.96, 0.97, 1.0) * exp(-d_knob * 0.22) * 0.30 * play_ease;
        col = mix(col, vec3<f32>(1.0), smoothstep(ph * 1.1, ph * 0.62, d_knob) * (0.72 + 0.28 * play_ease));
    }

    // 4. Minimalist Desktop Transport Controls (Prev / Play-Pause / Next)
    if (show_controls && u.ctrl_rect.z > 4.0) {
        let cx = u.ctrl_rect.x;
        let cy = u.ctrl_rect.y;
        let rad = u.ctrl_rect.z;
        let gap = u.ctrl_rect.w;
        let b_prev = draw_control_button(px, vec2<f32>(cx - gap, cy), rad * 0.90, 0, select(0.0, 1.0, abs(hovered_btn - 0.0) < 0.25), is_playing_raw, acc_c);
        let b_play = draw_control_button(px, vec2<f32>(cx, cy), rad * 1.12, 1, select(0.0, 1.0, abs(hovered_btn - 1.0) < 0.25), is_playing_raw, acc_c);
        let b_next = draw_control_button(px, vec2<f32>(cx + gap, cy), rad * 0.90, 2, select(0.0, 1.0, abs(hovered_btn - 2.0) < 0.25), is_playing_raw, acc_c);
        col = mix(col, b_prev.rgb, b_prev.a);
        col = mix(col, b_play.rgb, b_play.a);
        col = mix(col, b_next.rgb, b_next.a);
    }

    // 5. Peak-Craft Audio Visualizer (pearlescent frosted-white core + gentle tinted glow — never muddy!)
    if (viz_enabled && u.viz_rect.z > 32.0 && u.viz_rect.w > 24.0) {
        let rel = (px - u.viz_rect.xy) / u.viz_rect.zw;
        if (rel.x >= -0.02 && rel.x <= 1.02 && rel.y >= -0.22 && rel.y <= 1.32) {
            let vw = u.viz_rect.z;
            let vh = u.viz_rect.w;
            // Subtle cool/warm pearlescent separation so bars ALWAYS stand out crisply against the backdrop.
            let cool_pearl = mix(vec3<f32>(0.84, 0.90, 0.99), acc_c, 0.18);
            let warm_pearl = mix(vec3<f32>(0.99, 0.95, 0.92), hi_c, 0.22);
            let grad_col = mix(cool_pearl, warm_pearl, clamp(rel.x, 0.0, 1.0));
            let tip_col = vec3<f32>(0.97, 0.98, 1.0);
            let glow_tint = mix(acc_c, tip_col, 0.48);

            if (viz_style < 1.5) {
                let count = 48.0;
                let cell_w = vw / count;
                let idx_f = clamp(floor(rel.x * count), 0.0, count - 1.0);
                let center_x = u.viz_rect.x + (idx_f + 0.5) * cell_w;
                let t = (idx_f + 0.5) / count;
                // Logarithmic symmetric mapping: energetic bass centers, crisp mids, airy outer edges.
                let sym = abs(t * 2.0 - 1.0);
                let mapped_t = pow(sym, 1.25);
                let e_l = sample_arr(u.spectrum_l, mapped_t, 54.0);
                let e_r = sample_arr(u.spectrum_r, mapped_t, 54.0);
                let raw_e = select(e_l, e_r, t >= 0.5);
                let breath = 0.025 + 0.015 * sin(time_sec * 1.4 + t * 5.0);
                let amp = clamp(mix(breath, max(raw_e, 0.02), play_ease), 0.0, 1.0);
                let peak_v = clamp(sample_arr(u.peaks, mapped_t, 54.0) * play_ease, 0.0, 1.08);
                let bar_w = max(2.2, cell_w * 0.46);
                let half_r = bar_w * 0.5;

                if (viz_style < 0.5) {
                    // Studio Capsules + soft lower reflection + floating peak-hold micro-dot.
                    let base_y = u.viz_rect.y + vh * 0.80;
                    let bar_h = max(bar_w * 0.65, amp * vh * 0.72);
                    let bc = vec2<f32>(center_x, base_y - bar_h * 0.5);
                    let db = sd_round_box(px - bc, vec2<f32>(half_r, bar_h * 0.5), half_r);
                    // Clean subtle bloom pass (never muddy).
                    let bloom = exp(-max(db, 0.0) * 0.22) * amp * 0.16;
                    col += glow_tint * bloom;
                    let vgrad = clamp((base_y - px.y) / max(bar_h, 1.0), 0.0, 1.0);
                    col = mix(col, mix(grad_col * 0.84, tip_col, vgrad), smoothstep(0.9, -0.6, db) * (0.48 + 0.48 * amp));

                    // Crisp 2.4px peak-hold micro-dot.
                    if (peak_v > amp + 0.06) {
                        let py_dot = base_y - (peak_v * vh * 0.72 + 6.0);
                        let dd = length(px - vec2<f32>(center_x, py_dot));
                        col += tip_col * exp(-dd * 0.42) * 0.18 * play_ease;
                        col = mix(col, vec3<f32>(1.0), smoothstep(2.4, 0.9, dd) * 0.92 * play_ease);
                    }

                    // Soft low-opacity reflection below baseline.
                    let ref_h = bar_h * 0.30;
                    let rc = vec2<f32>(center_x, base_y + 4.0 + ref_h * 0.5);
                    let dr = sd_round_box(px - rc, vec2<f32>(half_r, ref_h * 0.5), half_r);
                    let fade_r = clamp(1.0 - (px.y - base_y - 4.0) / max(ref_h, 1.0), 0.0, 1.0);
                    col = mix(col, grad_col, smoothstep(0.9, -0.6, dr) * fade_r * 0.16 * (0.4 + 0.6 * amp));
                } else {
                    // Center Pulse / Mirror Capsules + hairline spine + dual peak dots.
                    let cy = u.viz_rect.y + vh * 0.50;
                    let bar_h = max(bar_w * 0.55, amp * vh * 0.84);
                    let db = sd_round_box(px - vec2<f32>(center_x, cy), vec2<f32>(half_r, bar_h * 0.5), half_r);
                    let bloom = exp(-max(db, 0.0) * 0.22) * amp * 0.16;
                    col += glow_tint * bloom;
                    let dist_from_mid = clamp(abs(px.y - cy) / max(bar_h * 0.5, 1.0), 0.0, 1.0);
                    col = mix(col, mix(grad_col * 0.86, tip_col, dist_from_mid), smoothstep(0.9, -0.6, db) * (0.46 + 0.50 * amp));

                    if (peak_v > amp + 0.06) {
                        let off_p = peak_v * vh * 0.42 + 6.0;
                        let dt = length(px - vec2<f32>(center_x, cy - off_p));
                        let db_dot = length(px - vec2<f32>(center_x, cy + off_p));
                        let dm = min(dt, db_dot);
                        col = mix(col, vec3<f32>(1.0), smoothstep(2.3, 0.85, dm) * 0.88 * play_ease);
                    }
                    let spine = smoothstep(1.0, 0.0, abs(px.y - cy)) * smoothstep(0.0, 0.05, rel.x) * smoothstep(1.0, 0.95, rel.x);
                    col += vec3<f32>(1.0) * spine * 0.16;
                }
            } else {
                // Silk Ribbon: lush 3-layer translucent aurora waveforms with vertical fill gradients.
                let env = pow(sin(clamp(rel.x, 0.0, 1.0) * 3.14159265), 0.68);
                let cy = u.viz_rect.y + vh * 0.52;
                let sym = abs(rel.x * 2.0 - 1.0);
                let mapped_x = pow(sym, 1.2);
                let s_l = clamp(sample_arr(u.spectrum_l, mapped_x, 54.0), 0.0, 1.25);
                let s_r = clamp(sample_arr(u.spectrum_r, mapped_x, 54.0), 0.0, 1.25);
                let s_m = 0.5 * (s_l + s_r);

                let breath = 0.055 + 0.02 * sin(time_sec * 1.1 + rel.x * 6.0);
                let a1 = mix(breath, max(s_l, 0.10), play_ease) * env;
                let a2 = mix(breath * 0.85, max(s_r, 0.08), play_ease) * env;
                let a3 = mix(breath * 0.65, max(s_m, 0.06), play_ease) * env;

                let phase1 = rel.x * 11.5 - time_sec * 2.2;
                let phase2 = rel.x * 9.0 + time_sec * 1.75 + 1.2;
                let phase3 = rel.x * 14.5 - time_sec * 2.75 + 2.4;

                let h1 = a1 * vh * 0.58 * (0.58 + 0.42 * sin(phase1));
                let h2 = a2 * vh * 0.52 * (0.58 + 0.42 * cos(phase2));
                let h3 = a3 * vh * 0.36 * (0.52 + 0.48 * sin(phase3));

                let y1 = cy - h1;
                let y2 = cy + h2;
                let y3 = cy - h3;

                // Soft vertical aurora ribbon fills fading gracefully into the centerline.
                let f1_mask = smoothstep(-1.0, 2.0, px.y - y1) * smoothstep(-1.0, 2.0, cy - px.y);
                let f1_grad = pow(clamp((px.y - y1) / max(cy - y1, 1.0), 0.0, 1.0), 0.75);
                let f1_col = mix(tip_col, mix(acc_c, cool_pearl, 0.45), f1_grad);
                col = mix(col, f1_col, f1_mask * (1.0 - f1_grad * 0.78) * (0.26 + 0.20 * a1));

                let f2_mask = smoothstep(-1.0, 2.0, y2 - px.y) * smoothstep(-1.0, 2.0, px.y - cy);
                let f2_grad = pow(clamp((y2 - px.y) / max(y2 - cy, 1.0), 0.0, 1.0), 0.75);
                let f2_col = mix(warm_pearl, mix(mid_c, cool_pearl, 0.65), f2_grad);
                col = mix(col, f2_col, f2_mask * (1.0 - f2_grad * 0.78) * (0.24 + 0.18 * a2));

                let f3_mask = smoothstep(-1.0, 2.0, px.y - y3) * smoothstep(-1.0, 2.0, cy - px.y);
                col = mix(col, cool_pearl, f3_mask * 0.12 * a3);

                // Luminous multi-layer crests with clean, restrained glow halos.
                let d1 = abs(px.y - y1);
                let d2 = abs(px.y - y2);
                let d3 = abs(px.y - y3);
                col += glow_tint * exp(-d1 * 0.18) * (0.14 + 0.26 * a1);
                col += cool_pearl * exp(-d2 * 0.18) * (0.11 + 0.22 * a2);
                col += warm_pearl * exp(-d3 * 0.22) * (0.08 + 0.16 * a3);

                col = mix(col, vec3<f32>(1.0), smoothstep(2.3, 0.5, d1) * (0.78 + 0.20 * a1));
                col = mix(col, mix(cool_pearl, vec3<f32>(1.0), 0.55), smoothstep(2.1, 0.5, d2) * 0.84);
                col = mix(col, mix(warm_pearl, vec3<f32>(1.0), 0.35), smoothstep(1.8, 0.45, d3) * 0.62);

                // Delicate center spine fading softly toward the outer edges.
                let baseline = smoothstep(1.1, 0.0, abs(px.y - cy)) * env;
                col += vec3<f32>(1.0) * baseline * (0.18 + 0.12 * sub_bass * play_ease);
            }
        }
    }

    return vec4<f32>(clamp(col, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
