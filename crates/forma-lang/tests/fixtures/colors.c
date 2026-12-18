/** 文: partial C23 lexical tokens. */
/\
/ continued line note 猫 \
next physical row is still a comment
co\
nst unsigned _BitInt(32) café = 0b1101'0001uwb;
const double 咖\u00E9 = .5e-2 + 0x1.fp+2;
const unsigned char *name = u8"\"quoted\" /* text */ 雪 \
second row";
const unsigned ch = u8'Z';
#if 0
const char *not_raw = R"(syntax)";
#endif
%:define JOIN(a,b) a %:%: b
#define NOTE /* block
inside a directive */ 99
#if 0
#in\
clude <private/do_not_open.h>
#embed "must-not-read.bin"
#endif
bool enabled = true;
void answer(void) { int and = 19; (void)and; }
