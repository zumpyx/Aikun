// 应用外壳:登录门卫 + 侧栏布局 + 路由(admin 页面按角色守卫)
import { Suspense, lazy, useState } from 'react'
import { Navigate, Route, Routes, useLocation } from 'react-router-dom'
import { LoginForm } from './pages/Login'
import Landing from './pages/landing/Landing'
import { Shell } from './components/Shell'
import { useAuth } from './lib/auth'
import { Loader2 } from 'lucide-react'

const Dashboard = lazy(() => import('./pages/Dashboard'))
const Wallet = lazy(() => import('./pages/Wallet'))
const Providers = lazy(() => import('./pages/Providers'))
const ProxyPool = lazy(() => import('./pages/ProxyPool'))
const Users = lazy(() => import('./pages/Users'))
const Billing = lazy(() => import('./pages/Billing'))
const Keys = lazy(() => import('./pages/Keys'))
const Models = lazy(() => import('./pages/Models'))
const Logs = lazy(() => import('./pages/Logs'))
const Docs = lazy(() => import('./pages/Docs'))

function Loading() {
  return (
    <div className="flex h-64 items-center justify-center">
      <Loader2 className="size-6 animate-spin text-muted-foreground" />
    </div>
  )
}

function AdminRoute({ children }: { children: React.ReactNode }) {
  const { isAdmin } = useAuth()
  if (!isAdmin) return <Navigate to="/" replace />
  return <>{children}</>
}

function LoginGate() {
  const { ready, user } = useAuth()
  const loc = useLocation()
  const [wantLogin, setWantLogin] = useState(false)
  if (!ready) return <Loading />
  if (!user) {
    if (wantLogin) {
      return (
        <div className="flex min-h-screen items-center justify-center bg-background px-4">
          <LoginForm onBack={() => setWantLogin(false)} />
        </div>
      )
    }
    return <Landing onLogin={() => setWantLogin(true)} />
  }
  return (
    <Shell>
      <Suspense fallback={<Loading />}>
        <Routes key={loc.pathname}>
          <Route path="/" element={<Dashboard />} />
          <Route path="/wallet" element={<Wallet />} />
          <Route path="/keys" element={<Keys />} />
          <Route path="/logs" element={<Logs />} />
          <Route path="/docs" element={<Docs />} />
          <Route path="/providers" element={<AdminRoute><Providers /></AdminRoute>} />
          {/* 反代应用页已并入渠道页;旧地址(/proxies、/proxies/:app)跳转过去 */}
          <Route path="/proxies/*" element={<Navigate to="/providers" replace />} />
          <Route path="/proxy-pool" element={<AdminRoute><ProxyPool /></AdminRoute>} />
          <Route path="/users" element={<AdminRoute><Users /></AdminRoute>} />
          <Route path="/billing" element={<AdminRoute><Billing /></AdminRoute>} />
          <Route path="/models" element={<AdminRoute><Models /></AdminRoute>} />
          <Route path="*" element={<Navigate to="/" replace />} />
        </Routes>
      </Suspense>
    </Shell>
  )
}

export default function App() {
  return (
    <Routes>
      <Route path="/*" element={<LoginGate />} />
    </Routes>
  )
}
