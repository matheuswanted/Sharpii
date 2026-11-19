using Microsoft.AspNetCore.Http;
using System.Linq;
using System.Net;
using System.Threading.Tasks;
using VendorSmart.Core.AccessControl.Repositories;
using VendorSmart.Core.AccessControl.UseCases.AccessKeyManagement;
using VendorSmart.Core.Common;

namespace VendorCoreApi.Middlewares;

public class AccessKeyMiddleware(RequestDelegate next)
{
    private readonly RequestDelegate _next = next;

    public async Task Invoke(HttpContext httpContext, AuthorizationStore authorizationStore, AccessKeyService accessKeyService, AccessKeyRepository accessKeyRepository)
    {
        try
        {
            await _next(httpContext);
        }
        finally
        {
            if (authorizationStore.AccessKey != null && (httpContext.Response.StatusCode is (int)HttpStatusCode.OK || httpContext.Response.StatusCode is (int)HttpStatusCode.NoContent))
            {
                var accessKeyData = await accessKeyService.GetAccessKeyByUuid(authorizationStore.AccessKey);
                if (accessKeyData.Value != null && accessKeyData.Value.DisposeAfterUrl != null)
                {
                    var isValidRequest = accessKeyData.Value.DisposeAfterUrl.Any(t => t.Matches(httpContext.Request.Method, httpContext.Request.Path));
                    if (isValidRequest)
                    {
                        accessKeyData.Value.IsDeleted = true;
                        if (accessKeyData.Value.Tag != null)
                        {
                            foreach (var relatedKey in await accessKeyRepository.GetByTag(accessKeyData.Value.Tag))
                            {
                                relatedKey.IsDeleted = true;
                            }
                        }
                        await accessKeyRepository.SaveAsync();
                    }
                }
            }
        }
    }
}
