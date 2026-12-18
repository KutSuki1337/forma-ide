/** 文字: lexical C++23. */
#if 0
#include "must-not-open.hpp"
#if __has_include(<need/no_lookup.hpp>)
#endif
#endif
namespace scope { constexpr int κ = 0xCA'FE; using Item = int; }
constexpr const char8_t* operator ""_tag(const char8_t* p, decltype(sizeof(0))) { return p; }
const auto source = u8R\
"TAG(head 猫 )TA\
G" is not the end // this is literal
actual )TAG"_tag;
const auto small = L"wide \"quote\"";
const auto zero = R"(raw \n; // not a comment)";
const char32_t glyph = U'界';
const auto scientific = 0x1.f4p-9;
const int twice = 0b10'0011;
template<class T> struct Vec {};
Vec<::scope::Item> concrete;
const auto ordinary = true and not false;
#if 0
const auto value = 2 <=> 3;
#endif
