import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { getNativeReasoningHistory, setNativeReasoningHistory } from '@/api/credentials'
import { SettingGroup } from '@/components/console/setting-row'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { extractErrorMessage } from '@/lib/utils'

export function NativeReasoningHistorySetting() {
  const client = useQueryClient()
  const query = useQuery({ queryKey: ['nativeReasoningHistory'], queryFn: getNativeReasoningHistory })
  const mutation = useMutation({
    mutationFn: setNativeReasoningHistory,
    onSuccess: async (data) => {
      await client.cancelQueries({ queryKey: ['nativeReasoningHistory'] })
      client.setQueryData(['nativeReasoningHistory'], data)
      toast.success(`原生历史推理回传已${data.enabled ? '开启' : '关闭'}，对新请求生效`)
    },
  })
  return (
    <SettingGroup title="原生历史推理回传" description="默认关闭。不影响模型当前的思考能力，也不会把历史思考拼进普通正文。保存后对新请求生效，处理中请求保持原设置。">
      <div className="space-y-3">
        <div className="flex items-center justify-between gap-3">
          <span role="status">{query.isError ? '当前设置读取失败' : query.data ? `当前生效：${query.data.enabled ? '开启' : '关闭'}` : '正在读取当前设置…'}</span>
          <Switch aria-label="启用原生历史推理回传" checked={query.data?.enabled ?? false} disabled={!query.data || query.isError || mutation.isPending} onCheckedChange={(enabled) => mutation.mutate(enabled)} />
        </div>
        <p className="text-xs leading-relaxed text-muted-foreground">开启后，通过独立字段回传符合条件的历史推理；缺少有效签名、存在多个推理块或正在压缩历史时仍会省略。关闭时省略历史推理，保留正文、工具调用和工具结果。</p>
        {mutation.isPending && <p role="status" className="text-xs text-muted-foreground">正在保存…</p>}
        {query.isError && <div role="alert" className="text-sm text-destructive">读取失败：{extractErrorMessage(query.error)} <Button size="sm" variant="outline" disabled={query.isFetching} onClick={() => void query.refetch()}>重试</Button></div>}
        {mutation.isError && <p role="alert" className="text-sm text-destructive">保存失败：{extractErrorMessage(mutation.error)}。请刷新确认服务器设置。</p>}
      </div>
    </SettingGroup>
  )
}
