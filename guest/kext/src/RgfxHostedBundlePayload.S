.section __TEXT,__const

.p2align 3
.globl _rgfx_hosted_payload_info_plist
_rgfx_hosted_payload_info_plist:
    .incbin "reims-graphics.bundle/Contents/Info.plist"

.p2align 3
.globl _rgfx_hosted_payload_code_resources
_rgfx_hosted_payload_code_resources:
    .incbin "reims-graphics.bundle/Contents/_CodeSignature/CodeResources"

.p2align 4
.globl _rgfx_hosted_payload_exec
_rgfx_hosted_payload_exec:
    .incbin "reims-graphics.bundle/Contents/MacOS/reims-graphics"
