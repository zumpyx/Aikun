/** @type {import('tailwindcss').Config} */
export default {
  content: ['./index.html', './src/**/*.{ts,tsx}'],
  theme: {
    extend: {
      colors: {
        border: '#e5e8ec',
        background: '#f7f8fa',
        foreground: '#242930',
        muted: { DEFAULT: '#f2f4f6', foreground: '#4f5660' },
        // 主按钮近黑,强调色只用于链接和当前项
        primary: { DEFAULT: '#171b20', foreground: '#f7f8fa' },
        cobalt: { DEFAULT: '#2b62d9', deep: '#1d4ed8' },
        destructive: { DEFAULT: '#b4403a', foreground: '#f7f8fa' },
        card: { DEFAULT: '#ffffff', foreground: '#242930' },
      },
    },
  },
  plugins: [],
}
