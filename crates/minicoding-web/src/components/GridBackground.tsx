/**
 * 极简中性背景层（Linear / Claude 开发者工具风格）：
 * 零动画开销、零视觉干扰，仅在顶部提供极克制的低饱和氛围渐变。
 */
export function GridBackground() {
  return (
    <div aria-hidden="true" className="pointer-events-none fixed inset-0 -z-10 overflow-hidden">
      <div
        className="absolute -top-48 left-1/2 h-80 w-[48rem] -translate-x-1/2 rounded-full blur-3xl opacity-60 dark:opacity-40"
        style={{
          background:
            "radial-gradient(circle, color-mix(in srgb, var(--color-accent) 7%, transparent), transparent 72%)",
        }}
      />
    </div>
  );
}
