/**
 * 极简工程微网格背景层（RFC-0005 Track D）：
 * 以克制的低对比度点阵网格和顶角径向微光呈现专业开发者工具视觉，零动画开销。
 */
export function GridBackground() {
  return (
    <div aria-hidden="true" className="pointer-events-none fixed inset-0 -z-10 overflow-hidden">
      <div
        className="dot-grid absolute inset-0"
        style={{
          backgroundSize: "24px 24px",
        }}
      />
      <div
        className="absolute -top-40 left-1/2 h-96 w-[44rem] -translate-x-1/2 rounded-full blur-3xl"
        style={{
          background:
            "radial-gradient(circle, color-mix(in srgb, var(--color-accent) 10%, transparent), transparent 70%)",
        }}
      />
    </div>
  );
}
