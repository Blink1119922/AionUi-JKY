import { ipcBridge } from '@/common';
import { isBackendHttpError } from '@/common/adapter/httpBridge';
import { useTranslation } from 'react-i18next';
import { Button, Message, Spin } from '@arco-design/web-react';
import React from 'react';
import { useParams, useNavigate } from 'react-router-dom';
import useSWR from 'swr';
import TeamPage from './TeamPage';

const TeamIndex: React.FC = () => {
  const { id } = useParams<{ id: string }>();

  const { t } = useTranslation();
  const navigate = useNavigate();
  const warned = React.useRef<string>(undefined);
  const {
    data: team,
    isLoading,
    error,
    mutate,
  } = useSWR(id ? `team/${id}` : null, () => ipcBridge.team.get.invoke({ id: id! }));

  const denied = isBackendHttpError(error) && [403, 404].includes(error.status);
  const missing = denied || (!isLoading && !team && !error);
  React.useEffect(() => {
    if (!missing || !id || warned.current === id) return;
    warned.current = id;
    Message.warning(t('team.notFound'));
    void navigate('/guid', { replace: true });
  }, [missing, id, navigate, t]);
  if (missing) return <Spin loading />;
  if (team) return <TeamPage key={team.id} team={team} />;
  if (isLoading) return <Spin loading />;
  return (
    <div role='alert' className='flex items-center justify-center gap-8px h-full'>
      {t('team.loadError')}
      <Button onClick={() => void mutate()}>{t('common.retry')}</Button>
    </div>
  );
};

export default TeamIndex;
