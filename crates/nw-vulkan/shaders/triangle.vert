#version 460

// On a 64x64 target, the sloped edge runs from pixel corner (64, 0) to (0, 32).
// Pixel (x, y) is covered exactly when x + 2y <= 62, and no centre is on an edge.
const vec2 POSITIONS[3] = vec2[](vec2(-1, -1), vec2(1, -1), vec2(-1, 0));

void main() {
    gl_Position = vec4(POSITIONS[gl_VertexIndex], 0, 1);
}
