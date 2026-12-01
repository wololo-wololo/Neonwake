#version 460
layout(location = 0) out vec4 color;

void main() {
    // Every channel is different, so swapped channels fail. Bytes: ff 00 33 99.
    color = vec4(1.0, 0.0, 0.2, 0.6);
}
