const TARGET_IS_SRGB: bool = false;
@group(0) @binding(0) var atlas: texture_2d<f32>;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) extent: vec2<f32>,
    @location(2) texel: vec2<f32>,
    @location(3) clip: vec4<f32>,
    @location(4) params: vec2<f32>,
    @location(5) color: vec4<f32>,
}
@vertex fn vs(@location(0) p:vec2<f32>, @location(1) local:vec2<f32>,
              @location(2) extent:vec2<f32>, @location(3) texel:vec2<f32>,
              @location(4) clip:vec4<f32>, @location(5) params:vec2<f32>,
              @location(6) color:vec4<f32>) -> VsOut {
    return VsOut(vec4<f32>(p,0.0,1.0),local,extent,texel,clip,params,color);
}
@fragment fn fs(i:VsOut) -> @location(0) vec4<f32> {
    if any(i.pos.xy<i.clip.xy) || any(i.pos.xy>=i.clip.zw) { discard; }
    var a=1.0;
    if i.params.y>0.5 {
        a=textureLoad(atlas,vec2<i32>(floor(i.texel)),0).r;
    } else if i.params.x>0.0 {
        let q=abs(i.local)-i.extent+vec2<f32>(i.params.x);
        let d=length(max(q,vec2<f32>(0.0)))+min(max(q.x,q.y),0.0)-i.params.x;
        a=clamp(0.5-d,0.0,1.0);
    }
    var c=i.color.rgb;
    if TARGET_IS_SRGB {
        c=select(pow((c+vec3<f32>(0.055))/1.055,vec3<f32>(2.4)),c/12.92,c<=vec3<f32>(0.04045));
    }
    return vec4<f32>(c,i.color.a*a);
}
