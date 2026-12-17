use crate::layout;
use crate::source::Source;

component Image(src: Source, alt: String, width: u32 = 0, height: u32 = 0, sizes: String = String::new(), fill: bool = false, priority: bool = false, placeholder: String = String::new(), quality: u8 = 0, tag: String = String::new(), class: String = String::new()) {
    let img = layout::build(&layout::Props { src: &src, width: (width > 0).then_some(width), height: (height > 0).then_some(height), sizes: &sizes, fill, priority, blur: placeholder == "blur", quality: (quality > 0).then_some(quality), tag: &tag, class: &class });
    <view>
        <img src={img.src.clone()} srcset={img.srcset.clone()} sizes={img.sizes.clone()} width={img.width} height={img.height} loading={img.loading} decoding="async" fetchpriority={img.fetchpriority} alt={alt.clone()} class={img.class.clone()} style={img.style.clone()} />
    </view>
}
