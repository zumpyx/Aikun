/** @type {import('tailwindcss').Config} */
export default {
  content: ['./index.html', './src/**/*.{ts,tsx}'],
  theme: {
    extend: {
      colors: {
        border: 'hsl(214 32% 91%)',
        background: 'hsl(210 40% 98%)',
        foreground: 'hsl(222 47% 11%)',
        muted: { DEFAULT: 'hsl(210 40% 96%)', foreground: 'hsl(215 16% 47%)' },
        primary: { DEFAULT: 'hsl(221 83% 53%)', foreground: 'hsl(210 40% 98%)' },
        // 84% 60% 那档红太亮:白字按钮 3.61:1、红字 3.78:1,都不到 4.5;换成 red-600 一档
        destructive: { DEFAULT: 'hsl(0 72% 51%)', foreground: 'hsl(210 40% 98%)' },
        card: { DEFAULT: 'hsl(0 0% 100%)', foreground: 'hsl(222 47% 11%)' },
      },
    },
  },
  plugins: [],
}
