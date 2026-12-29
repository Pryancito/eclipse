// The scene, drawn on the card.
//
// Three ways of putting a shape on screen, and no more, because the painter
// upstream of this (`pintor.rs`) only ever asks for seven things:
//
//   1. «formas»: one instanced quad per shape, with a SIGNED DISTANCE FIELD
//      in the fragment. A rounded box, a disc, a ring and a thick segment are
//      four lines of arithmetic each, they come out antialiased for free, and
//      a ring needs no triangles at all. The CPU painter draws exactly these
//      with tiny-skia, so the two agree by construction.
//   2. «malla»: plain triangles, for the polygons a scene can name. A polygon
//      the model wrote can be concave, and no closed-form distance covers
//      that; it is triangulated on the CPU instead.
//   3. «letras»: one quad per character, sampling a coverage atlas rasterised
//      by the same font code the CPU painter uses. The glyphs are therefore
//      THE SAME glyphs, not a second rendering of the same font.
//
// Everything is in PIXELS, y downwards, like the scene's own coordinates and
// like `Canvas`. The only place that changes is `a_clip`.

struct Vista {
    // Width and height of the window in pixels. `z`/`w` are padding: a
    // uniform buffer binding is 16-byte aligned.
    tam: vec4<f32>,
};

@group(0) @binding(0) var<uniform> vista: Vista;

/// Pixels to clip space. Y is flipped here and nowhere else.
fn a_clip(p: vec2<f32>) -> vec4<f32> {
    return vec4<f32>(
        p.x / max(vista.tam.x, 1.0) * 2.0 - 1.0,
        1.0 - p.y / max(vista.tam.y, 1.0) * 2.0,
        0.0,
        1.0,
    );
}

/// The corner of the instance's quad this vertex is, as 0/1 in each axis.
fn esquina(i: u32) -> vec2<f32> {
    var k = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    return k[i];
}

// ---------------------------------------------------------------- formas ---

struct EntradaForma {
    // The quad to rasterise, in pixels: x0, y0, x1, y1. It is the shape's
    // bounding box grown by a pixel, so the antialiased edge has somewhere to
    // land.
    @location(0) caja: vec4<f32>,
    // Shape-specific. Box: centre.xy, half size.zw. Disc and ring:
    // centre.xy, radius.z. Segment: end A.xy, end B.zw.
    @location(1) a: vec4<f32>,
    // Box: corner radius in .x. Ring and segment: thickness in .x.
    @location(2) b: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) tipo: u32,
};

struct SalidaForma {
    @builtin(position) pos: vec4<f32>,
    @location(0) p: vec2<f32>,
    @location(1) a: vec4<f32>,
    @location(2) b: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) @interpolate(flat) tipo: u32,
};

@vertex
fn vs_forma(@builtin(vertex_index) i: u32, e: EntradaForma) -> SalidaForma {
    let u = esquina(i);
    let p = mix(e.caja.xy, e.caja.zw, u);
    var s: SalidaForma;
    s.pos = a_clip(p);
    s.p = p;
    s.a = e.a;
    s.b = e.b;
    s.color = e.color;
    s.tipo = e.tipo;
    return s;
}

/// Distance to a box of half-size `h` with corners of radius `r`, from a
/// point already measured from its centre.
fn sd_caja(p: vec2<f32>, h: vec2<f32>, r: f32) -> f32 {
    let rr = min(r, min(h.x, h.y));
    let q = abs(p) - h + vec2<f32>(rr, rr);
    return length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - rr;
}

/// Distance to the segment A-B.
fn sd_segmento(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / max(dot(ba, ba), 1.0e-6), 0.0, 1.0);
    return length(pa - ba * h);
}

@fragment
fn fs_forma(s: SalidaForma) -> @location(0) vec4<f32> {
    var d: f32;
    if (s.tipo == 0u) {
        d = sd_caja(s.p - s.a.xy, s.a.zw, s.b.x);
    } else if (s.tipo == 1u) {
        d = length(s.p - s.a.xy) - s.a.z;
    } else if (s.tipo == 2u) {
        // A ring whose OUTER edge is the radius given, like `Canvas::ring`:
        // the stroke sits inside, so its middle is half a thickness in.
        d = abs(length(s.p - s.a.xy) - (s.a.z - s.b.x * 0.5)) - s.b.x * 0.5;
    } else {
        d = sd_segmento(s.p, s.a.xy, s.a.zw) - s.b.x * 0.5;
    }
    // One pixel of edge, centred on the shape's true boundary. The same rule
    // tiny-skia's analytic antialiasing follows.
    let cob = clamp(0.5 - d, 0.0, 1.0);
    if (cob <= 0.0) {
        discard;
    }
    return vec4<f32>(s.color.rgb, s.color.a * cob);
}

// ----------------------------------------------------------------- malla ---

struct EntradaMalla {
    @location(0) p: vec2<f32>,
    @location(1) color: vec4<f32>,
};

struct SalidaMalla {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs_malla(e: EntradaMalla) -> SalidaMalla {
    var s: SalidaMalla;
    s.pos = a_clip(e.p);
    s.color = e.color;
    return s;
}

@fragment
fn fs_malla(s: SalidaMalla) -> @location(0) vec4<f32> {
    return s.color;
}

// ---------------------------------------------------------------- letras ---

struct EntradaLetra {
    @location(0) caja: vec4<f32>,
    @location(1) uv: vec4<f32>,
    @location(2) color: vec4<f32>,
};

struct SalidaLetra {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

@group(1) @binding(0) var atlas: texture_2d<f32>;
@group(1) @binding(1) var muestreador: sampler;

@vertex
fn vs_letra(@builtin(vertex_index) i: u32, e: EntradaLetra) -> SalidaLetra {
    let u = esquina(i);
    var s: SalidaLetra;
    s.pos = a_clip(mix(e.caja.xy, e.caja.zw, u));
    s.uv = mix(e.uv.xy, e.uv.zw, u);
    s.color = e.color;
    return s;
}

@fragment
fn fs_letra(s: SalidaLetra) -> @location(0) vec4<f32> {
    let cob = textureSample(atlas, muestreador, s.uv).r;
    if (cob <= 0.0) {
        discard;
    }
    return vec4<f32>(s.color.rgb, s.color.a * cob);
}

// ------------------------------------------------------------------ capa ---

// The controls, which LunUI hands over already painted: one texel per pixel,
// alpha already multiplied. A triangle that covers the window and a fetch with
// no sampler, so nothing is filtered and nothing can blur.

@group(1) @binding(0) var capa: texture_2d<f32>;

@vertex
fn vs_capa(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let u = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(u.x * 2.0 - 1.0, 1.0 - u.y * 2.0, 0.0, 1.0);
}

@fragment
fn fs_capa(@builtin(position) p: vec4<f32>) -> @location(0) vec4<f32> {
    let q = vec2<i32>(p.xy);
    if (any(q >= vec2<i32>(textureDimensions(capa)))) {
        discard;
    }
    return textureLoad(capa, q, 0);
}
