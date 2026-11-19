using Microsoft.AspNetCore.Mvc;
using VendorSmart.Core.Common.Commands;
using VendorSmart.Core.Common.Data;
using VendorSmart.Core.Common.Responses;

namespace VendorSmart.Core.Administration.Endpoints;

[Route("api/v1/email-suppression-status")]
public class EmailSupressionStatusController(ISuppressionsStatusHandler getSuppressionsStatusQueryHandler)
{
    private readonly ISuppressionsStatusHandler _getSuppressionsStatusQueryHandler = getSuppressionsStatusQueryHandler;

    [HttpPost()]
    [ProducesResponseType(typeof(EmailSuppressionStatusResponse), 200)]
    public async Task<VsApiResult<EmailSuppressionStatusResponse>> CheckSuppressionStatus([FromBody] EmailSuppressionStatusCommand command)
    {
        return await _getSuppressionsStatusQueryHandler.Execute(command);
    }
}
